//! Schema creation and updates.
//!
//! Provides the `create_schema` tool for creating custom schemas with explicit
//! field and relationship definitions.

pub mod description;
pub mod extends_chain;
pub mod field_references;

use crate::behaviors::SchemaNodeBehavior;
use crate::markdown::MarkdownError;
use crate::models::schema::SchemaField;
use crate::models::{schema_node, NodeUpdate, SchemaNode};
use crate::services::error::NodeServiceError;
use crate::services::{CreateNodeParams, NodeService};
use nodespace_types::RelationshipPath;
pub use nodespace_types::{
    CreateSchemaOutput, CreateSchemaParams, FieldRename, FieldValueAddition, SchemaUpdateOutput,
    UpdateSchemaParams,
};
use serde_json::Value;
use std::sync::Arc;

/// How many definitions are named when `update_schema` holds a change for
/// them. They go into one sentence a person reads; the rest are counted.
const FIELD_CHANGE_REFERENCES_SHOWN: usize = 10;

/// Reserved core property names that conflict with system properties
const RESERVED_CORE_PROPERTIES: &[&str] = &[
    "id",
    "node_type",
    "content",
    "version",
    "type_chain",
    "parent_id",
    "root_id",
    "created_at",
    "modified_at",
    "status",
    "priority",
    "due_date",
    "due",
];

/// Report malformed entries in a `create_schema`/`update_schema` `fields` array
/// with enough context for the caller to repair the exact element at fault.
///
/// Serde's own error for this payload names only the absent key — for a field
/// array it cannot say which element lacked it. That is actionable for a human
/// reading a stack trace and useless to an LLM constructing the call: with no
/// position, the model edits an element that was already correct and each retry
/// loses more information than the last.
///
/// Returns `Ok(())` when `fields` is absent or every entry has both `name` and
/// `type` — the payload then proceeds to normal deserialization, so this
/// function only ever converts an error into a better-located error.
fn describe_malformed_fields(params: &Value, key: &str) -> Result<(), MarkdownError> {
    let Some(fields) = params.get(key).and_then(Value::as_array) else {
        return Ok(());
    };

    // An entry that declares nothing at all is dropped rather than reported —
    // see `drop_empty_field_entries`, which runs after this check for exactly
    // that reason. Skipping it HERE rather than removing it first is what keeps
    // the reported positions honest: dropping first renumbers the array, so a
    // problem in the caller's `fields[1]` would come back named `fields[0]` and
    // send the caller to edit an entry it never got wrong.
    //
    // Unless nothing else declares anything either. An array of only-null
    // entries is a caller that never expressed a single field, and reporting
    // that is the whole point: dropping them all would leave `fields: []`,
    // which `handle_create_schema` reads as a deliberate fieldless schema and
    // creates one — a silent wrong success in place of a correctable error.
    let any_informative = fields.iter().any(|f| !is_informationless_field_entry(f));

    let mut problems: Vec<String> = Vec::new();
    for (idx, field) in fields.iter().enumerate() {
        if any_informative && is_informationless_field_entry(field) {
            continue;
        }
        let Some(obj) = field.as_object() else {
            problems.push(format!(
                "{key}[{idx}] is {}, not an object",
                json_type_name(field)
            ));
            continue;
        };
        // Identify the element by name where one exists — a name is far easier
        // for the caller to match against what it sent than a bare index.
        let label = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.trim().is_empty())
            .map(|n| format!("{key}[{idx}] (\"{n}\")"))
            .unwrap_or_else(|| format!("{key}[{idx}]"));

        // Not `key` — that names the array being checked, and shadowing it here
        // with a per-entry property name gives one identifier two meanings in a
        // function whose whole job is naming things precisely.
        for required_key in ["name", "type"] {
            // `null` counts as missing, not as present-with-a-value. Serde's
            // own message for a null here is `invalid type: null, expected a
            // string`, which names neither the key nor the entry — the bare,
            // unlocatable error this function exists to replace.
            let missing = match obj.get(required_key) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.trim().is_empty(),
                Some(_) => false,
            };
            if missing {
                problems.push(format!("{label} is missing \"{required_key}\""));
            }
        }
    }

    if problems.is_empty() {
        return Ok(());
    }

    Err(MarkdownError::invalid_params(format!(
        // No "Invalid parameters:" prefix — Display for InvalidParams already
        // writes "invalid params: ", and the model reads the doubled preamble first.
        "{}. Every entry in \"{key}\" needs both \"name\" and \"type\", \
         e.g. {{\"name\":\"amount\",\"type\":\"number\"}}. Re-send the call with only the \
         listed entries corrected — leave every other field exactly as it was.",
        problems.join("; ")
    )))
}

/// Drop entries from a `fields`-shaped array whose every value is null.
///
/// An entry like `{"description":null,"name":null}` declares nothing: there is
/// no field name to store under and no type to store. Rejecting it is
/// technically correct and practically harmful — it fails a call whose other
/// entries were complete, and the caller's next attempt mutates the parts that
/// were already right.
///
/// Observed live on the locked model, on the retry that had just correctly
/// repaired a missing top-level `name`:
///
/// ```json
/// {"fields":[ …status…, …estimated_days…, {"description":null,"name":null}],
///  "name":"Feature Write-up"}
/// ```
///
/// Both real fields were well-formed and the schema name was right. The call
/// was rejected for the null entry, and the following attempt added a stray
/// `field_values` key, then the one after abandoned `create_schema` entirely
/// and called `create_node` against a type that had never been created. One
/// informationless entry cost the whole chain.
///
/// Deliberately narrow, and NOT a general "ignore bad fields" rule. An entry
/// with a real `name` but a missing `type` is a genuine mistake the caller must
/// see and fix — `describe_malformed_fields` still reports it, and still
/// reports an all-null entry's siblings. This drops only entries that carry no
/// signal at all, so nothing a caller expressed is silently discarded.
///
/// Runs AFTER `describe_malformed_fields`, never before. That check reports
/// problems by array position, and dropping first renumbers the array — a
/// problem the caller has at `fields[1]` would be reported as `fields[0]` and
/// send it to rewrite an entry that was already correct. `describe_malformed_fields`
/// therefore skips these entries itself, which leaves the positions intact and
/// makes it the one place the "declares nothing" rule is applied. It also means
/// an array of ONLY such entries has already been rejected by the time this
/// runs, so this can never empty a non-empty `fields` array.
fn drop_empty_field_entries(params: &mut Value, key: &str) {
    let Some(fields) = params.get_mut(key).and_then(Value::as_array_mut) else {
        return;
    };
    fields.retain(|entry| !is_informationless_field_entry(entry));
}

/// Whether a `fields`-shaped entry declares nothing at all: an object whose
/// every value is null, or one with no keys.
///
/// A non-object is NOT informationless — it is a caller mistake, and
/// `describe_malformed_fields` reports it with its position rather than
/// removing it silently.
fn is_informationless_field_entry(entry: &Value) -> bool {
    entry
        .as_object()
        .is_some_and(|obj| obj.values().all(Value::is_null))
}

/// Report a missing REQUIRED TOP-LEVEL key on `create_schema` with an
/// instruction the caller can act on, before serde reports it as a bare name.
///
/// Sibling of [`describe_malformed_fields`], which does the same job one level
/// down (a malformed entry *inside* the `fields` array). This covers the case
/// that array-level check cannot see: a payload whose `fields` are all
/// well-formed but which omits the schema's own `name`.
///
/// **Why this is needed rather than left to the grammar.** Tool-call arguments
/// are NOT constrained to the tool's JSON schema on this stack. llama.cpp emits
/// `tool-create-schema ::= ("create_schema") gemma4-dict`, where `gemma4-dict`
/// is any well-formed JSON object — so `required: ["name", "fields"]` is never
/// enforced during sampling. That is a documented upstream limitation, not a
/// local defect: a llama.cpp collaborator states "Gemma 4 only forces the
/// structure, not the arguments", because `json-schema-to-grammar.cpp` "only
/// produces rules for JSON and not Gemma's fc notation"
/// (ggml-org/llama.cpp discussion 21839). The PR that would add
/// schema-constrained decoding for this format has been open and unreviewed for
/// months, and its own reported blocker is enum constraints on required
/// properties — exactly the shape `create_schema` has. So the constraint has to
/// be applied here, at our boundary.
///
/// **Why this reports rather than repairs.** The four `repair_*` functions in
/// `agent_loop` fix malformations that are mechanical and unambiguous — a key
/// carrying its own quote marks means the same key without them. A missing
/// schema name is not that: the correct value would have to be inferred from
/// the user's prose, which is interpretation, and the repair doctrine
/// deliberately stops short of it. Naming the type wrongly is worse than asking
/// again, because the id derives from it and every later call must match.
///
/// Measured on the locked model: 17 of 17 failing `create_schema` calls in one
/// run began `{"fields":[…]}` with a correct, complete fields array and no
/// top-level `name`. Serde's own message for that is `missing field \`name\``,
/// which carries no repair instruction — and the model re-sent the identical
/// payload until the duplicate-call guard broke the loop.
fn describe_missing_top_level_keys(params: &Value) -> Result<(), MarkdownError> {
    // Only meaningful for an object payload; anything else fails later with a
    // clearer type error than this function could add.
    let Some(obj) = params.as_object() else {
        return Ok(());
    };

    // What is wrong with `name`, phrased to complete "\"name\" is required and
    // …". `None` is the measured case; the others reach the same bare serde
    // error this function exists to replace (`invalid type: null, expected a
    // string`), which names neither the key nor what to do about it. A model
    // that appends `"name": null` to a field entry — the shape
    // `drop_empty_field_entries` exists for — writes it at the top level too.
    let name_problem: Option<String> = match obj.get("name") {
        None => Some("was not sent".to_string()),
        Some(Value::Null) => Some("was sent as null".to_string()),
        Some(Value::String(s)) if s.trim().is_empty() => Some("was sent empty".to_string()),
        Some(Value::String(_)) => None,
        Some(other) => Some(format!("was sent as {}", json_type_name(other))),
    };
    let Some(name_problem) = name_problem else {
        return Ok(());
    };

    // Reflect back what the call DID carry, so the model can see its fields
    // survived and that only the one key needs adding. Without this the model
    // has no signal distinguishing "add a key" from "the whole call was wrong",
    // and it re-sends the payload rewritten rather than extended.
    let field_names: Vec<String> = obj
        .get("fields")
        .and_then(Value::as_array)
        .map(|fields| {
            fields
                .iter()
                .filter_map(|f| f.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let kept = if field_names.is_empty() {
        String::new()
    } else {
        format!(
            " Your \"fields\" are correct and must be re-sent unchanged ({}).",
            field_names.join(", ")
        )
    };

    Err(MarkdownError::invalid_params(format!(
        // No "Invalid parameters:" prefix — Display for InvalidParams already
        // writes "invalid params: ".
        "\"name\" is required and {name_problem}. It must be a non-empty string: the DISPLAY \
         NAME of the type being created, in the user's own words, singular — e.g. \
         {{\"name\": \"Ticket\", \"fields\": [...]}}. It is a top-level parameter, NOT an entry \
         in \"fields\".{kept} Re-send the same call with \"name\" set."
    )))
}

/// Warn on explicit field names that shadow a reserved core property.
///
/// A name colliding with a reserved core property is reported as a warning
/// rather than rejected, leaving the choice with the caller — this mirrors how
/// the description-inference route treated the same collision before it was
/// deleted (ADR-063). `fields` is otherwise stored verbatim.
fn warn_reserved_property_names(fields: Vec<SchemaField>) -> (Vec<SchemaField>, Vec<String>) {
    let mut warnings = Vec::new();
    for field in &fields {
        if RESERVED_CORE_PROPERTIES.contains(&field.name.as_str()) {
            warnings.push(format!(
                "Field name '{}' matches a reserved core property and may be shadowed by it. \
                 Consider a more specific name.",
                field.name
            ));
        }
    }
    (fields, warnings)
}

/// Fill in `friendlyName` for any field in `new_fields` where the caller
/// omitted it, then disambiguate a derived value that collides with a
/// friendly_name already in use by `existing` or by an earlier field in this
/// same batch.
///
/// `SchemaField::friendly_name` is non-optional in storage, but callers of
/// `create_schema`/`update_schema` (the agent included) are not required to
/// supply it — `#[serde(default)]` on the field accepts an absent value as an
/// empty string, and this is the one place that empty string gets replaced
/// with a real label, via [`derive_friendly_name`]. This is THE write
/// boundary: every field that passes through here on its way into storage
/// carries a populated `friendly_name`, so no reader anywhere else needs a
/// fallback or null-check.
///
/// Collision disambiguation exists because humanizing a name
/// (`derive_friendly_name`'s job) is a display-only operation that can give two
/// storage keys one label: adding `storyPoints` next to an existing
/// `story_points` derives "Story points" for both. Only a *derived* value is
/// ever adjusted — a friendly_name the caller explicitly supplied is never
/// rewritten out from under them, even if it collides; that ambiguity is
/// their call, not this function's to silently correct.
fn apply_friendly_name_defaults(existing: &[SchemaField], new_fields: &mut [SchemaField]) {
    let mut taken: std::collections::HashSet<String> =
        existing.iter().map(|f| f.friendly_name.clone()).collect();

    for field in new_fields.iter_mut() {
        let was_omitted = field.friendly_name.trim().is_empty();
        if was_omitted {
            field.friendly_name = crate::models::schema::derive_friendly_name(&field.name);
            if taken.contains(&field.friendly_name) {
                field.friendly_name = disambiguate_friendly_name(&field.friendly_name, &field.name);
            }
        }
        taken.insert(field.friendly_name.clone());
    }
}

/// Append a disambiguator to `label` so it no longer collides with another
/// field's display label, using the full field name
/// (`"Employee name" -> "Employee name (employeeName)"`). `name` is unique
/// within a schema (a duplicate is rejected before this runs), so the result
/// is guaranteed unique too.
///
/// `pub(crate)` rather than private: `NodeService::update_schema_field_friendly_name`
/// (`services/node_service/schema.rs`) reuses this to apply the exact same
/// derive-and-disambiguate treatment `apply_friendly_name_defaults` gives an
/// omitted `friendly_name` on create/`add_fields`, so a blank value can never
/// reach storage through either path.
pub(crate) fn disambiguate_friendly_name(label: &str, name: &str) -> String {
    format!("{label} ({name})")
}

/// Reject relationships whose `targetType` does not name an existing schema.
///
/// `TARGET_TYPE_MUST_EXIST` (`skill_rules.rs`) already tells the model this in
/// prose, but nothing previously enforced it: `handle_create_schema` and
/// `handle_update_schema` both persisted a relationship's `targetType`
/// verbatim with no existence check, so a model that ignored the prose rule
/// (or split one request into two schemas and referenced the second before it
/// existed) got a silent success and a dangling reference instead of an
/// actionable error. `targetType: None` is left unvalidated — omitting the
/// target entirely is the documented escape hatch for "the type doesn't exist
/// yet."
///
/// `pending_schema_id` names the schema the calling operation is creating,
/// which does not exist yet and so cannot be found by lookup. A relationship
/// targeting it is nonetheless always resolvable — the target is guaranteed to
/// exist the moment the call commits — so it is accepted rather than treated
/// as dangling. Self-reference is a routine modelling shape (`supersedes` on
/// an ADR, `blocks` on a task, `parent` on a category), and rejecting it was a
/// false positive, not a safety property. Every other target keeps the lookup:
/// those genuinely can dangle, which is the case this guard was written for.
/// `handle_update_schema` passes `None` — the schema it edits already exists,
/// so a self-reference there resolves through the ordinary lookup.
///
/// A relationship may never target `ai-chat` or `ai-chat-message`: no node
/// may reference a chat (ADR-061 §8) or a message (ADR-088 §3), and a declared
/// link to one is exactly the reference
/// `NodeService` refuses at edge creation. Rejecting the declaration keeps a
/// provenance-style field from being modelled at all, rather than failing on
/// its first write.
async fn validate_relationship_targets(
    node_service: &Arc<NodeService>,
    relationships: &[crate::models::schema::SchemaRelationship],
    pending_schema_id: Option<&str>,
) -> Result<(), MarkdownError> {
    for rel in relationships {
        let Some(target_type) = rel.target_type.as_deref() else {
            continue;
        };
        let accepts_references = node_service
            .accepts_inbound_references(target_type)
            .await
            .map_err(|e| {
                MarkdownError::internal_error(format!(
                    "Failed to resolve the type chain of '{target_type}': {e}"
                ))
            })?;
        if !accepts_references {
            return Err(MarkdownError::invalid_params(format!(
                "Relationship '{}' targets '{}', an AI chat or one of its messages. No node \
                 may reference an AI chat or a message, so no relationship may target one.",
                rel.name, target_type
            )));
        }
        if pending_schema_id == Some(target_type) {
            continue;
        }
        let exists = node_service
            .get_schema_node(target_type)
            .await
            .map_err(|e| MarkdownError::internal_error(format!("Failed to get schema: {}", e)))?
            .is_some();
        if !exists {
            return Err(MarkdownError::invalid_params(format!(
                "Relationship '{}' targets '{}', which is not an existing schema. \
                 targetType must name a schema that already exists. If the user asked for \
                 both types, create '{}' first, then retry this call — declaring the \
                 relationship on this side gives the other end its accessor via the \
                 required reverseName. Omit the relationship only if '{}' is a type the \
                 user never asked for, rather than inventing one. (A relationship pointing \
                 back at the schema being created is allowed: give its schema ID, the \
                 kebab-case form of the name, e.g. 'customer-profile'.)",
                rel.name, target_type, target_type, target_type
            )));
        }
    }
    Ok(())
}

/// A schema a `create_schema`/`update_schema` call is saving, as it will stand
/// once the call commits. Lookups by id still return its old state (or nothing,
/// on create), so pairing validation reads this instead wherever the id
/// appears on an extends chain.
struct PendingSchema<'a> {
    id: &'a str,
    /// Extends chain after this call, nearest first, starting with `id`.
    chain: &'a [String],
    relationships: &'a [crate::models::schema::SchemaRelationship],
}

async fn type_chain(
    node_service: &Arc<NodeService>,
    type_id: &str,
    pending: &PendingSchema<'_>,
) -> Result<Vec<String>, MarkdownError> {
    if type_id == pending.id {
        return Ok(pending.chain.to_vec());
    }
    let mut chain = node_service
        .resolve_type_chain(type_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Failed to resolve extends chain of '{}': {}",
                type_id, e
            ))
        })?;
    // A descendant's stored chain runs through the pending schema into its
    // OLD ancestors; splice in the chain this call leaves it with.
    if let Some(at) = chain.iter().position(|scope| scope == pending.id) {
        chain.truncate(at);
        chain.extend_from_slice(pending.chain);
    }
    Ok(chain)
}

/// Reject an `in`-direction declaration that is not the exact mirror of a
/// forward (`out`) declaration on its `targetType`.
///
/// An `in` declaration never has edges of its own: it is `owner`'s name for
/// the far type's forward edge, and every write through it is stored as that
/// edge (see `NodeService::in_declaration_forward_name`). So it is only
/// meaningful when the far type's extends chain declares `reverseName` as
/// `out`, that declaration names this one back as its `reverseName`, targets
/// `owner` (or an ancestor), and the two agree on cardinality from each end.
/// Anything else saves a declaration that either can never be written — a
/// `required` one then reports missing forever — or that says one thing about
/// cardinality while storage enforces the forward side's.
///
/// `edgeFields` are rejected too: edge attributes are validated against the
/// forward declaration, so any declared here would be silently ignored.
///
/// The forward is looked up along the far type's whole extends chain, the same
/// inheritance the write path resolves by (ADR-078), with `pending` standing
/// in for the schema being saved.
async fn validate_in_declaration(
    node_service: &Arc<NodeService>,
    owner: &str,
    owner_chain: &[String],
    rel: &crate::models::schema::SchemaRelationship,
    pending: &PendingSchema<'_>,
) -> Result<(), MarkdownError> {
    use crate::models::schema::RelationshipDirection;

    let Some(far_type) = rel.target_type.as_deref() else {
        return Err(MarkdownError::invalid_params(format!(
            "Relationship '{}' is declared \"direction\":\"in\" without a targetType. An \
             inbound declaration names another type's outbound relationship from this end, \
             so targetType must name the type that declares '{}' as \"direction\":\"out\".",
            rel.name, rel.reverse_name
        )));
    };

    let mut forward = None;
    for scope in type_chain(node_service, far_type, pending).await? {
        forward = if scope == pending.id {
            pending
                .relationships
                .iter()
                .find(|r| r.name == rel.reverse_name)
                .cloned()
        } else {
            node_service
                .get_schema_node(&scope)
                .await
                .map_err(|e| MarkdownError::internal_error(format!("Failed to get schema: {}", e)))?
                .and_then(|s| {
                    s.relationships
                        .into_iter()
                        .find(|r| r.name == rel.reverse_name)
                })
        };
        if forward.is_some() {
            break;
        }
    }

    let Some(forward) = forward.filter(|f| f.direction == RelationshipDirection::Out) else {
        return Err(MarkdownError::invalid_params(format!(
            "Relationship '{}' is declared \"direction\":\"in\" with reverseName '{}', but \
             '{}' does not declare '{}' as \"direction\":\"out\". An inbound declaration is \
             this type's name for another type's outbound relationship: declare '{}' on \
             '{}' first (targetType '{}', reverseName '{}'), or declare the relationship \
             only from that side — its reverseName already gives this end its accessor.",
            rel.name,
            rel.reverse_name,
            far_type,
            rel.reverse_name,
            rel.reverse_name,
            far_type,
            owner,
            rel.name
        )));
    };

    let mut mismatches = Vec::new();
    if forward.reverse_name != rel.name {
        mismatches.push(format!(
            "its reverseName is '{}', not '{}'",
            forward.reverse_name, rel.name
        ));
    }
    if let Some(target) = forward.target_type.as_deref() {
        if !owner_chain.iter().any(|scope| scope == target) {
            mismatches.push(format!("it targets '{}', which '{}' is not", target, owner));
        }
    }
    if forward.reverse_cardinality != rel.cardinality {
        mismatches.push(format!(
            "its reverseCardinality ({:?}) differs from this cardinality ({:?})",
            forward.reverse_cardinality, rel.cardinality
        ));
    }
    if forward.cardinality != rel.reverse_cardinality {
        mismatches.push(format!(
            "its cardinality ({:?}) differs from this reverseCardinality ({:?})",
            forward.cardinality, rel.reverse_cardinality
        ));
    }
    if !mismatches.is_empty() {
        return Err(MarkdownError::invalid_params(format!(
            "Relationship '{}' is declared \"direction\":\"in\" as the inbound view of \
             '{}.{}', but they do not describe the same edge: {}. Make the two \
             declarations mirror each other.",
            rel.name,
            far_type,
            rel.reverse_name,
            mismatches.join("; ")
        )));
    }

    if rel.edge_fields.as_ref().is_some_and(|f| !f.is_empty()) {
        return Err(MarkdownError::invalid_params(format!(
            "Relationship '{}' is declared \"direction\":\"in\" with edgeFields. Edge \
             attributes belong on the outbound declaration '{}.{}', which validates them; \
             declare them there.",
            rel.name, far_type, rel.reverse_name
        )));
    }
    Ok(())
}

/// Validate every `in` declaration a save could affect, against the schema
/// as `pending` will leave it: its own, and — when `include_mirrors` —
/// every other schema's `in` declaration whose forward half resolves through
/// `pending`'s type. The second set is what keeps an update to the forward
/// side (removing it, re-adding it with another reverse name or cardinality,
/// or re-targeting `extends` away from the ancestor declaring it) from
/// silently breaking a pair validated when it was saved.
async fn validate_in_declarations_paired(
    node_service: &Arc<NodeService>,
    pending: &PendingSchema<'_>,
    include_mirrors: bool,
) -> Result<(), MarkdownError> {
    use crate::models::schema::RelationshipDirection;

    for rel in pending
        .relationships
        .iter()
        .filter(|r| r.direction == RelationshipDirection::In)
    {
        validate_in_declaration(node_service, pending.id, pending.chain, rel, pending).await?;
    }

    if !include_mirrors {
        return Ok(());
    }
    let schemas = node_service
        .get_all_schemas()
        .await
        .map_err(|e| MarkdownError::internal_error(format!("Failed to list schemas: {}", e)))?;
    for schema in schemas.iter().filter(|s| s.envelope.id != pending.id) {
        for rel in schema
            .relationships
            .iter()
            .filter(|r| r.direction == RelationshipDirection::In)
        {
            let Some(far_type) = rel.target_type.as_deref() else {
                continue;
            };
            if !type_chain(node_service, far_type, pending)
                .await?
                .iter()
                .any(|scope| scope == pending.id)
            {
                continue;
            }
            let owner_chain = type_chain(node_service, &schema.envelope.id, pending).await?;
            // Only a pairing rejection is re-framed as this change's fault; a
            // storage failure passes through with its own kind.
            validate_in_declaration(
                node_service,
                &schema.envelope.id,
                &owner_chain,
                rel,
                pending,
            )
            .await
            .map_err(|e| match e {
                MarkdownError::InvalidParams(message) => MarkdownError::invalid_params(format!(
                    "This change to '{}' would break '{}.{}', which mirrors it: {}",
                    pending.id, schema.envelope.id, rel.name, message
                )),
                other => other,
            })?;
        }
    }
    Ok(())
}

/// Append values to a field this schema inherited via `extends` (ADR-078).
///
/// Every appended value must carry `maps_to` naming a value the field already
/// has at some scope in the chain. That requirement is what keeps the
/// extension safe: a consumer reading at the parent's scope — a Play
/// condition, a query filter, a CEL expression written against the base type
/// with no knowledge this subtype exists — resolves the stored value through
/// the map and sees a value it was written to understand. A value with no
/// `maps_to` would be unresolvable at that scope, which is a correctness bug
/// rather than a cosmetic one.
///
/// The extension is stored on this schema as its own declaration of the field,
/// listing only the values it adds: the parent's values are not copied, so a
/// value the parent gains later is inherited live (the field's values are
/// built by [`extends_chain::flatten_chain_fields`]). The parent is left
/// untouched — its own vocabulary must not grow because a descendant extended
/// it.
///
/// Returns how many values were added.
fn extend_inherited_field(
    schema_id: &str,
    inherited: SchemaField,
    addition: &FieldValueAddition,
    fields: &mut Vec<SchemaField>,
) -> Result<usize, MarkdownError> {
    // The same gates as the own-field path, checked against the inherited
    // definition: extending a non-extensible or non-enum field is no more
    // legal through inheritance than it is directly.
    if inherited.extensible != Some(true) {
        return Err(MarkdownError::invalid_params(format!(
            "Field '{}' (inherited by '{}') is not extensible — add_field_values only \
             applies to fields declared with extensible: true.",
            addition.field, schema_id
        )));
    }
    if inherited.field_type != crate::models::SchemaFieldType::Enum {
        return Err(MarkdownError::invalid_params(format!(
            "Field '{}' (inherited by '{}') is type '{}', not 'enum' — add_field_values \
             only applies to enum fields.",
            addition.field, schema_id, inherited.field_type
        )));
    }

    // `inherited` is the ancestors' effective field, so it already holds every
    // value they have now. A previous extension may have stored values of its
    // own on this schema; they count as pre-existing too, both for collision
    // checks and as legal `maps_to` targets.
    let own = fields.iter().find(|f| f.name == addition.field);

    let mut existing_values: std::collections::HashSet<String> = inherited
        .core_values
        .iter()
        .flatten()
        .chain(inherited.user_values.iter().flatten())
        .chain(own.iter().flat_map(|f| {
            f.core_values
                .iter()
                .flatten()
                .chain(f.user_values.iter().flatten())
        }))
        .map(|ev| ev.value.clone())
        .collect();

    // Captured before any new value is inserted: a `maps_to` must name a value
    // the field had BEFORE this call, so two values added together cannot
    // resolve through each other.
    let preexisting: std::collections::HashSet<String> = existing_values.clone();

    for new_value in &addition.values {
        if existing_values.contains(&new_value.value) {
            return Err(MarkdownError::invalid_params(format!(
                "Value '{}' already exists on inherited field '{}' — add_field_values does \
                 not overwrite or merge colliding values.",
                new_value.value, addition.field
            )));
        }

        let Some(maps_to) = new_value
            .maps_to
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        else {
            return Err(MarkdownError::invalid_params(format!(
                "Value '{}' on inherited field '{}' must declare \"mapsTo\", naming which \
                 existing value it collapses to at the parent's scope — e.g. \
                 {{\"value\": \"{}\", \"label\": \"...\", \"mapsTo\": \"{}\"}}. Without it, a \
                 Play or query written against the base type would read a value it has no \
                 way to interpret.",
                new_value.value,
                addition.field,
                new_value.value,
                preexisting
                    .iter()
                    .next()
                    .map(String::as_str)
                    .unwrap_or("todo"),
            )));
        };

        if !preexisting.contains(maps_to) {
            let mut known: Vec<&str> = preexisting.iter().map(String::as_str).collect();
            known.sort_unstable();
            return Err(MarkdownError::invalid_params(format!(
                "Value '{}' on inherited field '{}' maps to '{}', which is not an existing \
                 value on that field. Existing values: {}.",
                new_value.value,
                addition.field,
                maps_to,
                known.join(", ")
            )));
        }

        existing_values.insert(new_value.value.clone());
    }

    // Store the extension as this schema's own declaration of the field,
    // listing only the added values, so they live on the extending schema
    // rather than mutating the parent. Append to the existing declaration if
    // one is already present.
    match fields.iter_mut().find(|f| f.name == addition.field) {
        Some(existing) => {
            existing
                .user_values
                .get_or_insert_with(Vec::new)
                .extend(addition.values.iter().cloned());
        }
        None => {
            let mut extension = inherited;
            extension.core_values = Some(Vec::new());
            extension.user_values = Some(addition.values.clone());
            fields.push(extension);
        }
    }

    Ok(addition.values.len())
}

/// Refuse added values that a type extending `schema_id` already added to the
/// same field, naming that type.
///
/// A descendant's stored extension lists only its own values, and the field's
/// values are the ancestors' plus each descendant's, so a parent adding a value
/// its descendant already carries would list it twice with two meanings. The
/// parent's author resolves it (rename the value, or drop the descendant's).
///
/// The descendants are read once for the whole call.
async fn reject_descendant_value_collisions(
    node_service: &Arc<NodeService>,
    schema_id: &str,
    additions: &[FieldValueAddition],
) -> Result<(), MarkdownError> {
    if additions.is_empty() {
        return Ok(());
    }
    let mut descendants = node_service
        .store()
        .get_subtype_closure(schema_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Failed to resolve the types extending '{schema_id}': {e}"
            ))
        })?;
    descendants.retain(|id| id != schema_id);
    descendants.sort();

    for id in &descendants {
        let schema = node_service.get_schema_node(id).await.map_err(|e| {
            MarkdownError::internal_error(format!("Failed to resolve schema '{id}': {e}"))
        })?;
        let Some(schema) = schema else { continue };
        for addition in additions {
            let Some(field) = schema.get_field(&addition.field) else {
                continue;
            };
            let held: std::collections::HashSet<&str> = field
                .core_values
                .iter()
                .flatten()
                .chain(field.user_values.iter().flatten())
                .map(|ev| ev.value.as_str())
                .collect();
            if let Some(clash) = addition
                .values
                .iter()
                .find(|v| held.contains(v.value.as_str()))
            {
                return Err(MarkdownError::invalid_params(format!(
                    "Value '{}' cannot be added to field '{}' of '{}': '{}', which extends it, \
                     already adds a value of that name. Choose a different value string, or \
                     remove it from '{}' first.",
                    clash.value, addition.field, schema_id, id, id
                )));
            }
        }
    }
    Ok(())
}

/// Which reserved-name category a relationship name falls into, if any. The
/// single source of truth for "is this name off-limits and why" — both
/// [`reject_reserved_relationship_names`] (the `add_relationships`/
/// `create_schema` side) and [`reject_reserved_relationship_removal_names`]
/// (the `remove_relationships` side) classify through this one function and
/// format their own, differently-worded messages from the result, so a
/// future change to *which* names are reserved only has one place to change
/// — the two call sites cannot drift apart on the policy itself, only on
/// wording.
enum ReservedRelationshipName {
    /// A built-in structural relationship (`has_child`, …). Never stored as
    /// a declaration (see `builtin_exclusion_sql`) — naming one is always
    /// either an outright collision (on the add side) or an inert no-op (on
    /// the remove side).
    Builtin,
    /// A type-system relationship (`extends`/`extended_by`, see
    /// `TYPE_SYSTEM_RELATIONSHIPS`). Only the forward spelling, `extends`, is
    /// ever stored as a `relationship_type` value (`set_schema_declarations`
    /// writes one row per declaration, keyed on the forward name) — so unlike
    /// `extends`, naming `extended_by` here was always an inert no-op, the
    /// same situation as the built-in branch above, not a real bypass; it is
    /// rejected anyway for the same early, consistent-feedback reason. The
    /// stored `extends` row is settable/clearable only through the schema
    /// definition's own `extends` key — never through a generic by-name
    /// relationship path.
    TypeSystem,
}

fn classify_reserved_relationship_name(name: &str) -> Option<ReservedRelationshipName> {
    if crate::models::schema::is_reserved_relationship_name(name) {
        Some(ReservedRelationshipName::Builtin)
    } else if crate::models::schema::is_type_system_relationship(name) {
        Some(ReservedRelationshipName::TypeSystem)
    } else {
        None
    }
}

/// Reject relationship declarations named after a built-in structural
/// relationship (`has_child`, `mentions`, `member_of`, `has_role`) — in either
/// direction.
///
/// **Forward `name`.** Declarations and the built-in primitives share the one
/// `relationship` table's `relationship_type` column, so a name collision would
/// make every type-keyed relationship query ambiguous — a correctness hazard,
/// not just a display glitch. Checked here so the error surfaces before any
/// write, and re-checked in `NodeService::set_schema_relationships` (the write
/// path) via the same shared predicate.
///
/// **`reverse_name`.** A different failure, so worth stating separately: a
/// reverse name is never written to `relationship_type` — it is a resolution
/// alias, matched by [`resolve_relationship_name`] to reach the inbound side of
/// an edge stored under the forward name. It therefore cannot make stored data
/// ambiguous. What it can do is nothing at all: that resolver short-circuits on
/// the built-in table before it ever consults a declaration, so
/// `reverseName: "has_child"` is unreachable — the built-in always wins, and
/// the reverse spelling the author chose silently resolves to something else.
/// Rejecting it keeps a declaration from being accepted as inert.
///
/// Both halves are checked because a relationship must name its edge from both
/// ends, so both names land in a namespace a caller can traverse by.
///
/// **Both built-in spellings are reserved**, not just the forward ones. A
/// built-in's inverse (`child_of`, `has_member`, …) is resolved from the
/// built-in table ahead of any declaration, so a schema claiming one as its
/// `name` or `reverseName` would be shadowed exactly the way `has_child` is.
fn reject_reserved_relationship_names(
    relationships: &[crate::models::schema::SchemaRelationship],
) -> Result<(), MarkdownError> {
    for rel in relationships {
        for (which, name) in [("name", &rel.name), ("reverseName", &rel.reverse_name)] {
            match classify_reserved_relationship_name(name) {
                Some(ReservedRelationshipName::Builtin) => {
                    return Err(MarkdownError::invalid_params(format!(
                        "Relationship {} '{}' is reserved for a built-in structural relationship \
                         ({}). Choose a different name.",
                        which,
                        name,
                        crate::models::schema::RESERVED_RELATIONSHIP_NAMES.join(", ")
                    )));
                }
                // Type-system names are rejected here but, unlike the
                // built-ins above, are still stored and read as ordinary
                // declarations — see `TYPE_SYSTEM_RELATIONSHIPS`. `extends`
                // reaches the relationship table only via the schema
                // definition's own `extends` key, which this handler
                // synthesizes.
                Some(ReservedRelationshipName::TypeSystem) => {
                    return Err(MarkdownError::invalid_params(format!(
                        "Relationship {} '{}' is reserved: '{}' describes the type system itself \
                         and is not declared as a relationship. Use the schema's own \"extends\" \
                         key instead — e.g. {{\"name\": \"Issue\", \"extends\": \"task\", \
                         \"fields\": [...]}}.",
                        which,
                        name,
                        crate::models::schema::EXTENDS_RELATIONSHIP,
                    )));
                }
                None => {}
            }
        }
    }
    Ok(())
}

/// Reject `extends`/`extended_by` from `remove_relationships`'s by-name
/// removal list — the same reserved names `add_relationships` blocks via
/// [`reject_reserved_relationship_names`] (both classify through
/// [`classify_reserved_relationship_name`]), applied to the removal side of
/// `update_schema`.
///
/// `remove_relationships` is a generic by-name removal over the same
/// relationship-table-backed declaration list `extends` is stored in (see
/// `TYPE_SYSTEM_RELATIONSHIPS`), so without this guard a caller could name
/// the type-system relationship here and silently clear a schema's `extends`
/// edge — contradicting `UpdateSchemaParams::extends`'s own contract that the
/// edge can only ever be re-targeted, never cleared. Built-in structural
/// names (`has_child`, …) are included too, for the same reason
/// `add_relationships` rejects them: they are never stored as declarations
/// (see `builtin_exclusion_sql`), so naming one here is already a no-op, and
/// rejecting it gives that consistent, early feedback instead of a silent
/// no-op.
fn reject_reserved_relationship_removal_names(names: &[String]) -> Result<(), MarkdownError> {
    for name in names {
        match classify_reserved_relationship_name(name) {
            Some(ReservedRelationshipName::Builtin) => {
                return Err(MarkdownError::invalid_params(format!(
                    "Relationship name '{}' is reserved for a built-in structural relationship \
                     ({}) and is never stored as a declaration, so it cannot be removed via \
                     remove_relationships.",
                    name,
                    crate::models::schema::RESERVED_RELATIONSHIP_NAMES.join(", ")
                )));
            }
            Some(ReservedRelationshipName::TypeSystem) => {
                return Err(MarkdownError::invalid_params(format!(
                    "Relationship name '{}' cannot be removed via remove_relationships: '{}' \
                     describes the type system itself. Use the schema's own \"extends\" key to \
                     re-target it to a different parent instead — there is no way to clear it.",
                    name,
                    crate::models::schema::EXTENDS_RELATIONSHIP,
                )));
            }
            None => {}
        }
    }
    Ok(())
}

/// Reject a `remove_relationships` name the schema does not declare itself.
///
/// Removal edits only the schema's own declarations, so any other name used
/// to remove nothing and report `relationships_removed: 0` with no reason. An
/// inherited name is the likely case: a schema's definition lists what it
/// inherits (ADR-078) alongside what it declares. That relationship belongs
/// to an ancestor, and the error names it so the caller can target the
/// schema that actually declares it.
async fn reject_undeclared_relationship_removals(
    node_service: &NodeService,
    schema_id: &str,
    names: &[String],
) -> Result<(), MarkdownError> {
    let (merged, owners) = node_service
        .resolve_relationships(schema_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Failed to resolve relationships for schema '{schema_id}': {e}"
            ))
        })?;
    for name in names {
        match owners.get(name) {
            Some(owner) if owner == schema_id => {}
            Some(owner) => {
                return Err(MarkdownError::invalid_params(format!(
                    "Relationship '{name}' is inherited by '{schema_id}' from '{owner}', not \
                     declared on '{schema_id}' itself, so it cannot be removed here. Remove it \
                     from '{owner}' instead — that removes it from every schema extending \
                     '{owner}'."
                )));
            }
            None => {
                let own: Vec<&str> = merged
                    .iter()
                    .filter(|r| owners.get(&r.name).is_some_and(|o| o == schema_id))
                    .map(|r| r.name.as_str())
                    .collect();
                let listed = if own.is_empty() {
                    "none".to_string()
                } else {
                    own.join(", ")
                };
                return Err(MarkdownError::invalid_params(format!(
                    "Schema '{schema_id}' declares no relationship named '{name}', so there is \
                     nothing to remove. Relationships it declares itself: {listed}."
                )));
            }
        }
    }
    Ok(())
}

/// Snapshot of every schema's `extends` edge, for chain walking.
///
/// Resolution needs a [`ParentLookup`](extends_chain::ParentLookup) that can
/// answer repeatedly while walking, but the store's accessors are `async` and
/// a walk is not. Loading the whole parent map once up front sidesteps that
/// without an `async` recursion.
///
/// Sourced from [`crate::db::SqliteStore::get_extends_parent_map`] — the same
/// single query every other extends-chain resolver in the codebase reads
/// from ([`NodeService::resolve_type_chain`], the playbook engine's own chain
/// resolution) — rather than re-deriving the map by loading every schema
/// and reading each one's `extends`. Both describe the same edges, but
/// `get_extends_parent_map` reads `in_node`/`out_node` directly off the
/// indexed `relationship` columns rather than parsing each declaration row's
/// `properties` JSON into a `SchemaRelationship` first, so this can no longer
/// independently drift from every other extends-chain reader the way two
/// separately-derived views of the same edges otherwise could.
async fn load_parent_map(
    node_service: &Arc<NodeService>,
) -> Result<std::collections::HashMap<String, String>, MarkdownError> {
    node_service
        .store()
        .get_extends_parent_map()
        .await
        .map_err(|e| MarkdownError::internal_error(format!("Failed to load extends edges: {e}")))
}

/// Validate the structural rules a schema is about to declare (ADR-089):
/// every type they name exists, and under `base` (the type the schema
/// extends, if any) they only tighten what the base already has in force.
///
/// Returns the rules that would then be in force for the schema's own nodes.
async fn validate_structural_rules(
    node_service: &Arc<NodeService>,
    schema_id: &str,
    base: Option<&str>,
    children: &crate::models::SchemaChildrenRule,
    parent: &crate::models::SchemaParentRule,
) -> Result<
    (
        crate::models::SchemaChildrenRule,
        crate::models::SchemaParentRule,
    ),
    MarkdownError,
> {
    let store = node_service.store();
    let internal = |what: &str, e: anyhow::Error| {
        MarkdownError::internal_error(format!("Failed to resolve {what}: {e}"))
    };

    // Each named type's chain: it proves the type exists, and answers
    // whether a narrowed list stays inside the base's.
    let mut chains: std::collections::HashMap<&str, Vec<String>> = std::collections::HashMap::new();
    for named in children.named_types().iter().chain(parent.named_types()) {
        if named.trim().is_empty() {
            return Err(MarkdownError::invalid_params(
                "A structural rule's \"types\" must name schema ids, e.g. \"types\": [\"task\"]."
                    .to_string(),
            ));
        }
        // A rule may name the type that declares it.
        let chain = if named == schema_id {
            vec![named.clone()]
        } else {
            let known = crate::models::CoreNodeType::from_id(named).is_some()
                || node_service
                    .get_schema_node(named)
                    .await
                    .map_err(|e| {
                        MarkdownError::internal_error(format!(
                            "Failed to look up type '{named}': {e}"
                        ))
                    })?
                    .is_some();
            if !known {
                return Err(MarkdownError::invalid_params(format!(
                    "'{schema_id}' names '{named}' in a structural rule, but no such type \
                     exists. Create it first, or name an existing type."
                )));
            }
            store
                .type_chain(named)
                .await
                .map_err(|e| internal(&format!("the type chain of '{named}'"), e))?
        };
        chains.insert(named.as_str(), chain);
    }
    let lists_nothing = [
        (
            "children",
            matches!(children, crate::models::SchemaChildrenRule::AnyExcept { types } if types.is_empty()),
        ),
        (
            "parent",
            matches!(parent, crate::models::SchemaParentRule::MustHaveParentOf { types } if types.is_empty()),
        ),
    ];
    if let Some((rule, _)) = lists_nothing.iter().find(|(_, empty)| *empty) {
        return Err(MarkdownError::invalid_params(format!(
            "The \"{rule}\" rule of '{schema_id}' names no types. List at least one, or \
             use a rule that takes none."
        )));
    }

    let (base_children, base_parent) = match base {
        Some(base) => store
            .structural_rules_in_force(base)
            .await
            .map_err(|e| internal(&format!("the structural rules of '{base}'"), e))?,
        None => Default::default(),
    };
    let base_name = base.unwrap_or_default();
    if !children.tightens(&base_children) {
        return Err(MarkdownError::invalid_params(format!(
            "'{schema_id}' cannot declare that \"children\" rule: '{base_name}', which it \
             extends, takes no children, and a subtype may only tighten its base's rules."
        )));
    }
    let is_a = |named: &str, allowed: &str| {
        chains
            .get(named)
            .is_some_and(|chain| chain.iter().any(|t| t == allowed))
    };
    if !parent.tightens(&base_parent, is_a) {
        return Err(MarkdownError::invalid_params(format!(
            "'{schema_id}' cannot declare that \"parent\" rule: it would relax the rule of \
             '{base_name}', which it extends ({}). A subtype may only tighten its base's rules.",
            serde_json::json!(base_parent)
        )));
    }
    Ok((children.over(&base_children), parent.over(&base_parent)))
}

/// Refuse a change to a schema's place in the type system that the type's
/// existing state does not allow. Run in `update_schema`'s Phase 0, against
/// the schema as it stood before the call, so a refusal is reported before
/// the renames are applied in memory and migrated in the write transaction.
///
/// - **A core type's parent, abstract flag and structural rules are the
///   registry's.** Every rule resolved in Rust answers from the registry, so
///   changing one here would leave the derived tables and the stored schema
///   saying something the registry does not.
/// - **Structural rules only tighten** (ADR-089). A new `children` or
///   `parent` rule, or a new base, is refused when the type's own rules would
///   relax the base's, when a type extending this one would then relax this
///   one's, or while a node of the type sits where the type's new rules in
///   force would not have admitted it. That last check covers the rules the
///   type itself declares or inherits. A new base also changes what the type
///   *is* for another type's rule (an `any_except` list that names the new
///   base, a `must_have_parent_of` list that named the old one); nodes already
///   placed are not searched for those, and are refused on their next move
///   instead, as ADR-089 accepts for existing trees.
/// - **Becoming abstract** is refused while a node has the type as its own:
///   such a node would hold a type that cannot be instantiated.
///
/// The instance checks read outside the transaction that later writes the
/// schema, so a node created between the check and the write is not seen. The
/// database triggers still refuse every later edge the rules do not allow.
async fn validate_type_system_changes(
    node_service: &Arc<NodeService>,
    schema: &crate::models::SchemaNode,
    params: &UpdateSchemaParams,
) -> Result<(), MarkdownError> {
    let changes_structure =
        params.extends.is_some() || params.children.is_some() || params.parent.is_some();
    if schema.is_core && (changes_structure || params.is_abstract.is_some()) {
        return Err(MarkdownError::invalid_params(format!(
            "'{}' is a core type; what it extends, whether it is abstract and its structural \
             rules cannot be changed.",
            schema.envelope.id
        )));
    }

    if changes_structure {
        let declared_base = schema.extends.clone();
        let base = params
            .extends
            .as_deref()
            .map(str::trim)
            .or(declared_base.as_deref());
        let children = params.children.as_ref().unwrap_or(&schema.children);
        let parent = params.parent.as_ref().unwrap_or(&schema.parent);
        let (children_in_force, parent_in_force) =
            validate_structural_rules(node_service, &schema.envelope.id, base, children, parent)
                .await?;

        let store = node_service.store();
        let internal = |what: String, e: anyhow::Error| {
            MarkdownError::internal_error(format!("Failed to {what}: {e}"))
        };

        // A type extending this one keeps its own declaration: it must still
        // only tighten the rule this type will now have in force.
        let parent_map = load_parent_map(node_service).await?;
        for subtype in parent_map.keys() {
            let chain = store
                .type_chain(subtype)
                .await
                .map_err(|e| internal(format!("resolve the type chain of '{subtype}'"), e))?;
            if subtype == &schema.envelope.id || !chain.contains(&schema.envelope.id) {
                continue;
            }
            let Some(sub_schema) = node_service.get_schema_node(subtype).await.map_err(|e| {
                MarkdownError::internal_error(format!("Failed to get schema '{subtype}': {e}"))
            })?
            else {
                continue;
            };
            let mut named_chains: std::collections::HashMap<&str, Vec<String>> =
                std::collections::HashMap::new();
            for named in sub_schema.parent.named_types() {
                let chain = store
                    .type_chain(named)
                    .await
                    .map_err(|e| internal(format!("resolve the type chain of '{named}'"), e))?;
                named_chains.insert(named.as_str(), chain);
            }
            let is_a = |named: &str, allowed: &str| {
                named_chains
                    .get(named)
                    .is_some_and(|chain| chain.iter().any(|t| t == allowed))
            };
            if !sub_schema.children.tightens(&children_in_force)
                || !sub_schema.parent.tightens(&parent_in_force, is_a)
            {
                return Err(MarkdownError::invalid_params(format!(
                    "'{}' cannot take those structural rules: '{}', which extends it, declares \
                     a rule they would make a relaxation. Change '{}' first.",
                    schema.envelope.id, subtype, subtype
                )));
            }
        }

        let breaking = store
            .node_breaking_rules(&schema.envelope.id, &children_in_force, &parent_in_force)
            .await
            .map_err(|e| internal(format!("check the nodes of '{}'", schema.envelope.id), e))?;
        if let Some((node_id, what)) = breaking {
            return Err(MarkdownError::invalid_params(format!(
                "'{}' cannot take those structural rules: node '{}' {}. Move or retype the \
                 nodes that break them first.",
                schema.envelope.id, node_id, what
            )));
        }
    }

    if params.is_abstract == Some(true) && !schema.is_abstract {
        let has_instances = node_service
            .store()
            .has_nodes_of_exact_type(&schema.envelope.id)
            .await
            .map_err(|e| {
                MarkdownError::internal_error(format!(
                    "Failed to check for nodes of type '{}': {}",
                    schema.envelope.id, e
                ))
            })?;
        if has_instances {
            return Err(MarkdownError::invalid_params(format!(
                "'{}' cannot become abstract: nodes of that type exist. Retype them to a \
                 subtype first.",
                schema.envelope.id
            )));
        }
    }

    Ok(())
}

/// Validate a pending `extends` target: it must exist, must be a schema, and
/// must not close a cycle.
///
/// Shared by `create_schema` and `update_schema` because an existing schema's
/// `extends` target can be re-pointed after creation, and a re-target can
/// introduce a cycle exactly as an initial declaration can.
async fn validate_extends_target(
    node_service: &Arc<NodeService>,
    schema_id: &str,
    parent_id: &str,
) -> Result<(), MarkdownError> {
    if parent_id.trim().is_empty() {
        return Err(MarkdownError::invalid_params(
            "\"extends\" must name the schema id of the type being specialized, e.g. \
             \"extends\": \"task\"."
                .to_string(),
        ));
    }

    // A self-extend is a cycle, but reporting it as one ("a extends a") reads
    // as a puzzle. Name it directly.
    if parent_id == schema_id {
        return Err(MarkdownError::invalid_params(format!(
            "Schema '{schema_id}' cannot extend itself."
        )));
    }

    // Existence, mirroring `validate_relationship_targets`'s check. A
    // dangling parent would produce a schema whose effective field set can
    // never resolve.
    let parent_exists = node_service
        .get_schema_node(parent_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Failed to check extends target '{parent_id}': {e}"
            ))
        })?
        .is_some();

    if !parent_exists {
        return Err(MarkdownError::invalid_params(format!(
            "\"extends\" target '{parent_id}' does not exist. Create that schema first, or \
             name an existing one."
        )));
    }

    let parent_map = load_parent_map(node_service).await?;
    let lookup = move |id: &str| parent_map.get(id).cloned();

    if let Some(cycle) = extends_chain::detect_cycle(schema_id, parent_id, &lookup) {
        return Err(MarkdownError::invalid_params(format!(
            "\"extends\" would create a cycle: {cycle}. A schema cannot transitively extend \
             itself."
        )));
    }

    Ok(())
}

/// [`NodeService::resolve_relationships`], mapping a storage-layer failure
/// to the same `MarkdownError::internal_error` shape both redeclaration
/// checks need. Shared because both the field-side and relationship-side
/// checks below call this against the same `parent_id` for their
/// cross-domain half.
async fn resolve_relationships_or_error(
    node_service: &Arc<NodeService>,
    parent_id: &str,
) -> Result<
    (
        Vec<crate::models::schema::SchemaRelationship>,
        std::collections::HashMap<String, String>,
    ),
    MarkdownError,
> {
    node_service
        .resolve_relationships(parent_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Failed to resolve relationships for '{parent_id}': {e}"
            ))
        })
}

/// [`NodeService::resolve_field_owners`], mapping a storage-layer failure the
/// same way [`resolve_relationships_or_error`] does — the field-owner
/// counterpart, used by [`validate_no_field_redeclaration`]'s same-domain
/// half and [`validate_no_relationship_redeclaration`]'s cross-domain half.
async fn resolve_field_owners_or_error(
    node_service: &Arc<NodeService>,
    parent_id: &str,
) -> Result<
    (
        Vec<SchemaField>,
        std::collections::HashMap<String, String>,
        Vec<String>,
    ),
    MarkdownError,
> {
    node_service
        .resolve_field_owners(parent_id)
        .await
        .map_err(|e| {
            // `e` already names whichever schema in the chain the underlying
            // lookup actually failed on (see `NodeService::get_schema_node`'s
            // own error context) — this wrapper describes the chain walk
            // `parent_id` kicked off, not the failing schema itself, so it
            // doesn't repeat `parent_id` as if it were that schema.
            MarkdownError::internal_error(format!(
                "Failed to resolve the field-owner chain starting from '{parent_id}': {e}"
            ))
        })
}

/// Reject a field this schema would inherit — same-domain (field vs. field)
/// or cross-domain (field vs. relationship).
///
/// Composition is additive only (ADR-078): an extending schema may add fields
/// but never redeclare one an ancestor already declares, with any attribute
/// differing or not. Checked against the **full resolved effective set**, not
/// just the parent's own directly-declared fields, via
/// [`NodeService::resolve_field_owners`], so a collision two levels up is
/// caught as readily as one with the immediate parent — and blamed on the
/// schema that actually declares it, not just the nearest ancestor.
///
/// ADR-078's additive-only rule is per declared *name*, not per field-vs-
/// relationship kind (see [`NodeService::resolve_relationships`]'s doc
/// comment) — a descendant declaring a field under a name an ancestor already
/// uses for a relationship is exactly as much a redeclaration as reusing a
/// field name would be, so the ancestor chain's relationship owners are
/// checked too, via [`NodeService::resolve_relationships`].
async fn validate_no_field_redeclaration(
    node_service: &Arc<NodeService>,
    parent_id: &str,
    own_fields: &[SchemaField],
) -> Result<(), MarkdownError> {
    // Concurrent, not sequential: the two resolutions are independent reads
    // against the same `parent_id` chain, so there is nothing for a
    // sequential await to buy — matches the same tokio::try_join! pattern
    // `playbook::validation`'s equivalent pair already uses, and for the
    // same reason (see that call site's comment on why collapsing to
    // whichever error arrives first loses nothing here either).
    let ((inherited, owners, _chain), (_, relationship_owners)) = tokio::try_join!(
        resolve_field_owners_or_error(node_service, parent_id),
        resolve_relationships_or_error(node_service, parent_id)
    )?;

    for field in own_fields {
        if let Some(existing) = inherited.iter().find(|f| f.name == field.name) {
            // Name the schema that actually DECLARES the field, not
            // `parent_id` unconditionally — `parent_id` is only the nearest
            // ancestor, and the collision may be several scopes further up
            // the chain. `owners` is exactly what `resolve_field_owners`
            // returns this information for; falling back to `parent_id`
            // only guards a lookup that should never miss, since `inherited`
            // and `owners` are built together over the same chain walk.
            let declaring_schema = owners
                .get(&field.name)
                .map(String::as_str)
                .unwrap_or(parent_id);
            return Err(MarkdownError::invalid_params(format!(
                "Field '{}' is already declared by '{}' (inherited via extends) and cannot be \
                 redeclared — composition is additive only, with no override or narrowing. \
                 The inherited field is type '{}'. Either drop it from this schema and use the \
                 inherited one, or give this field a different name.",
                field.name, declaring_schema, existing.field_type,
            )));
        }
    }

    for field in own_fields {
        if let Some(owner) = relationship_owners.get(&field.name) {
            return Err(MarkdownError::invalid_params(format!(
                "Field '{}' is already declared as a relationship by '{}' (inherited via \
                 extends) and cannot be redeclared as a field — composition is additive only \
                 across both domains, so a name claimed by either a field or a relationship \
                 cannot be reused as the other. Give this field a different name.",
                field.name, owner,
            )));
        }
    }

    Ok(())
}

/// Refuse a newly declared field or relationship name that a type extending
/// this schema already declares.
///
/// The ancestor checks ([`validate_no_field_redeclaration`] and
/// [`validate_no_relationship_redeclaration`]) look up the chain only, so a
/// base type could still add a name one of its subtypes declares, leaving
/// the override ADR-078 forbids. A name claimed by either a field or a
/// relationship cannot be reused as the other, so both domains are compared.
async fn validate_no_subtype_redeclaration(
    node_service: &Arc<NodeService>,
    schema_id: &str,
    new_field_names: &[&str],
    new_relationship_names: &[&str],
) -> Result<(), MarkdownError> {
    if new_field_names.is_empty() && new_relationship_names.is_empty() {
        return Ok(());
    }
    let subtypes = node_service
        .store()
        .get_subtype_closure(schema_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Failed to resolve the types extending '{schema_id}': {e}"
            ))
        })?;
    for subtype in subtypes.iter().filter(|id| id.as_str() != schema_id) {
        let Some(schema) = node_service.get_schema_node(subtype).await.map_err(|e| {
            MarkdownError::internal_error(format!("Failed to get schema '{subtype}': {e}"))
        })?
        else {
            continue;
        };
        let clash = |name: &str| {
            let as_field = schema.declared_fields().any(|f| f.name == name);
            let as_relationship = schema.relationships.iter().any(|r| r.name == name);
            (as_field, as_relationship)
        };
        for (names, kind) in [
            (new_field_names, "Field"),
            (new_relationship_names, "Relationship"),
        ] {
            for name in names {
                let (as_field, as_relationship) = clash(name);
                if as_field || as_relationship {
                    let declared_as = if as_field { "field" } else { "relationship" };
                    return Err(MarkdownError::invalid_params(format!(
                        "{kind} '{name}' is already declared as a {declared_as} by '{subtype}', \
                         which extends '{schema_id}', and cannot also be declared here — \
                         composition is additive only, with no override. Give it a different \
                         name, or remove it from '{subtype}' first."
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Resolve a schema's effective field set: its own fields plus every
/// ancestor's, nearest scope first.
///
/// This is what validation, defaulting and schema comprehension read instead
/// of a schema's own directly-declared `fields`. Parent schemas are read live
/// on every call rather than cached, so a value appended to an ancestor's enum
/// field via `add_field_values` is visible here on the next resolution with no
/// write to the descendant.
pub async fn resolve_effective_fields(
    node_service: &Arc<NodeService>,
    schema_id: &str,
) -> Result<Vec<SchemaField>, MarkdownError> {
    let parent_map = load_parent_map(node_service).await?;
    let lookup = {
        let parent_map = parent_map.clone();
        move |id: &str| parent_map.get(id).cloned()
    };
    let chain = extends_chain::resolve_ancestor_chain(schema_id, &lookup);

    let mut chain_fields: Vec<Vec<SchemaField>> = Vec::with_capacity(chain.len());
    for id in &chain {
        let schema = node_service.get_schema_node(id).await.map_err(|e| {
            MarkdownError::internal_error(format!("Failed to resolve schema '{id}': {e}"))
        })?;
        // A missing mid-chain schema means the edge set references something
        // deleted. Contribute nothing rather than failing the read: the
        // descendant's own fields still resolve, and schema deletion with a
        // live extends chain is explicitly out of scope (ADR-078).
        //
        // Not covered by packages/core/tests/it/schema_chain_blindness_guard_test.rs's
        // structural guard: this `if let Some(schema) = schema { ... }`
        // self-referential reshadow of `schema` is invisible to that
        // scanner by design (its third documented false-negative class —
        // see that file's module doc). This read is correct — it's this
        // function's own per-hop step of the chain-walk the guard exists
        // to distinguish real bugs from — but a future edit here isn't
        // structurally protected the way most `get_schema_node` call sites
        // are; review it with the same care ADR-078 changes always need.
        if let Some(schema) = schema {
            chain_fields.push(schema.declared_fields().cloned().collect());
        }
    }

    Ok(extends_chain::flatten_chain_fields(chain_fields))
}

/// Reject a relationship this schema would inherit — same-domain
/// (relationship vs. relationship) or cross-domain (relationship vs. field).
///
/// Composition is additive only (ADR-078): an extending schema may add
/// relationships but never redeclare one an ancestor already declares, with
/// any attribute differing or not — the relationship counterpart to
/// [`validate_no_field_redeclaration`]. Checked against the **full resolved
/// effective set**, not just the parent's own directly-declared
/// relationships, via [`NodeService::resolve_relationships`], so a collision
/// two levels up is caught as readily as one with the immediate parent.
///
/// ADR-078's additive-only rule is per declared *name*, not per field-vs-
/// relationship kind (see [`NodeService::resolve_relationships`]'s doc
/// comment) — a descendant declaring a relationship under a name an ancestor
/// already uses for a field is exactly as much a redeclaration as reusing a
/// relationship name would be, so the ancestor chain's field owners are
/// checked too, via [`NodeService::resolve_field_owners`].
async fn validate_no_relationship_redeclaration(
    node_service: &Arc<NodeService>,
    parent_id: &str,
    own_relationships: &[crate::models::schema::SchemaRelationship],
) -> Result<(), MarkdownError> {
    // Concurrent, not sequential — see `validate_no_field_redeclaration`'s
    // identical `tokio::try_join!` for why.
    let ((inherited, owners), (_, field_owners, _)) = tokio::try_join!(
        resolve_relationships_or_error(node_service, parent_id),
        resolve_field_owners_or_error(node_service, parent_id)
    )?;

    for rel in own_relationships {
        if let Some(existing) = inherited.iter().find(|r| r.name == rel.name) {
            // Name the schema that actually DECLARES the relationship, not
            // `parent_id` unconditionally — `parent_id` is only the nearest
            // ancestor, and the collision may be several scopes further up
            // the chain. `owners` is exactly what `resolve_relationships`
            // returns this information for; falling back to `parent_id`
            // only guards a lookup that should never miss, since `inherited`
            // and `owners` are built together over the same chain walk.
            let declaring_schema = owners
                .get(&rel.name)
                .map(String::as_str)
                .unwrap_or(parent_id);
            return Err(MarkdownError::invalid_params(format!(
                "Relationship '{}' is already declared by '{}' (inherited via extends) and \
                 cannot be redeclared — composition is additive only, with no override or \
                 narrowing. The inherited relationship targets '{}'. Either drop it from this \
                 schema and use the inherited one, or give this relationship a different name.",
                rel.name,
                declaring_schema,
                existing.target_type.as_deref().unwrap_or("*"),
            )));
        }
    }

    for rel in own_relationships {
        if let Some(owner) = field_owners.get(&rel.name) {
            return Err(MarkdownError::invalid_params(format!(
                "Relationship '{}' is already declared as a field by '{}' (inherited via \
                 extends) and cannot be redeclared as a relationship — composition is additive \
                 only across both domains, so a name claimed by either a field or a \
                 relationship cannot be reused as the other. Give this relationship a \
                 different name.",
                rel.name, owner,
            )));
        }
    }

    Ok(())
}

/// Reject a name shared between this schema's own `fields` and its own
/// `relationships` — the chain-length-one case of the same invariant
/// [`validate_no_field_redeclaration`]/[`validate_no_relationship_redeclaration`]
/// enforce across an extends chain. ADR-078's cross-domain rule is per
/// declared name, not per ancestor scope: a single schema declaring a field
/// and a relationship under the same name is exactly as ambiguous as a
/// descendant doing so against an ancestor, just with no chain resolution
/// needed to see it.
///
/// `relationships` holds only declarations a caller authored: a schema's
/// parent is its `extends`, not an entry here, so an ordinary field legally
/// named "extends" collides with nothing.
fn validate_no_same_schema_field_relationship_collision(
    fields: &[SchemaField],
    relationships: &[crate::models::schema::SchemaRelationship],
) -> Result<(), MarkdownError> {
    for field in fields {
        if let Some(rel) = relationships.iter().find(|r| r.name == field.name) {
            return Err(MarkdownError::invalid_params(format!(
                "'{}' cannot be declared as both a field and a relationship on the same \
                 schema — a name must resolve unambiguously as one or the other, the same \
                 additive-only rule that applies across an extends chain. This schema's \
                 relationship '{}' targets '{}'. Rename the field or the relationship.",
                field.name,
                rel.name,
                rel.target_type.as_deref().unwrap_or("*"),
            )));
        }
    }

    Ok(())
}

/// Envelope keys that neither the CEL bridge's core keys nor the reserved
/// property names cover.
const OTHER_ENVELOPE_KEYS: [&str; 3] = ["title", "lifecycle_status", "properties"];

/// Whether `name` is a key a field would be read as instead: a core key of the
/// CEL bridge (`id`, `node_type`, `content`, `version`, `type_chain`), a
/// reserved core property (`parent_id`, `root_id`, the dates and the task
/// fields), or another key of the node's envelope.
fn is_reserved_field_name(name: &str) -> bool {
    crate::playbook::cel::is_core_key(name)
        || RESERVED_CORE_PROPERTIES.contains(&name)
        || OTHER_ENVELOPE_KEYS.contains(&name)
}

/// Refuse a custom field named after an envelope key, or after a type: a type's
/// id is the name of its bucket in `properties`, and a field of that name is
/// read as the bucket.
async fn reject_reserved_custom_field_name(
    node_service: &Arc<NodeService>,
    name: &str,
) -> Result<(), MarkdownError> {
    let is_type = crate::models::CoreNodeType::from_id(name).is_some()
        || node_service
            .get_schema_node(name)
            .await
            .map_err(|e| MarkdownError::internal_error(format!("Failed to get schema: {e}")))?
            .is_some();
    if is_reserved_field_name(name) || is_type {
        return Err(MarkdownError::invalid_params(format!(
            "'{name}' cannot be the name of a field added to a built-in type: it names {}. \
             Choose another name.",
            if is_type {
                "a type, and a type's name is the bucket its fields are stored in"
            } else {
                "a key every node has"
            }
        )));
    }
    Ok(())
}

/// A `system` field's vocabulary is the maintaining code's, so a caller adds no
/// value to it (ADR-112 section 12); a `core` field's extensible list is still
/// the user's to extend.
fn reject_values_added_to_a_system_field(
    field: &SchemaField,
    schema_id: &str,
) -> Result<(), MarkdownError> {
    if field.protection == crate::models::SchemaProtectionLevel::System {
        return Err(MarkdownError::invalid_params(format!(
            "Field '{}' on schema '{schema_id}' is system-protected: the code that maintains it \
             owns its values, so add_field_values cannot extend it.",
            field.name
        )));
    }
    Ok(())
}

/// Refuse a field name that an instance of `schema_id`, or of a type extending
/// it, reads as a relationship (ADR-112 section 5).
///
/// `relationship_names_of` lists what a filter on a type can follow: the
/// relationships the type declares or inherits under their forward names, and
/// the ones other types declare toward it under their reverse names (a task's
/// `blocked_by` and `project`). The field-versus-relationship checks above see
/// forward names only, so a custom field could be named after a reverse name
/// and never be read as the field.
async fn reject_names_read_as_relationships(
    node_service: &Arc<NodeService>,
    schema_id: &str,
    names: &[&str],
    change: ParentChange<'_>,
) -> Result<(), MarkdownError> {
    if names.is_empty() {
        return Ok(());
    }
    let internal = |e: &dyn std::fmt::Display| {
        MarkdownError::internal_error(format!(
            "Failed to read the relationships of '{schema_id}': {e}"
        ))
    };
    let closure = node_service
        .store()
        .get_subtype_closure(schema_id)
        .await
        .map_err(|e| internal(&e))?;
    // What a call that re-targets `extends` leaves a type reading: not what the
    // old parent gave it, and what the new one gives.
    let moved = change.new.filter(|new| Some(*new) != change.old);
    let from_old = match (moved, change.old) {
        (Some(_), Some(old)) => crate::ops::query_ops::relationship_names_of(node_service, old)
            .await
            .map_err(|e| internal(&e))?,
        _ => Vec::new(),
    };
    let from_new = match moved {
        Some(new) => crate::ops::query_ops::relationship_names_of(node_service, new)
            .await
            .map_err(|e| internal(&e))?,
        None => Vec::new(),
    };
    for type_id in std::iter::once(&schema_id.to_string()).chain(closure.iter()) {
        let mut read = crate::ops::query_ops::relationship_names_of(node_service, type_id)
            .await
            .map_err(|e| internal(&e))?;
        read.retain(|(name, _)| !from_old.iter().any(|(gone, _)| gone == name));
        read.extend(from_new.iter().cloned());
        read.retain(|(name, _)| !change.freed.contains(name));
        for name in names {
            if let Some((_, far)) = read.iter().find(|(read_as, _)| read_as == name) {
                return Err(MarkdownError::invalid_params(format!(
                    "'{name}' cannot be a field of '{schema_id}': a '{type_id}' node reads \
                     '{name}' as a relationship{}, and a name must resolve as a field or a \
                     relationship, never both. Give the field a different name.",
                    far.as_deref()
                        .map(|far| format!(" (to a '{far}' node)"))
                        .unwrap_or_default()
                )));
            }
        }
    }
    Ok(())
}

/// What a schema edit does to the chain the checks above read: the parent it
/// leaves, the parent it takes, and the relationships it removes by name, which
/// free their names in the same call.
#[derive(Clone, Copy)]
struct ParentChange<'a> {
    old: Option<&'a str>,
    new: Option<&'a str>,
    freed: &'a [String],
}

impl ParentChange<'static> {
    /// A call that changes nothing about the chain.
    const NONE: Self = Self {
        old: None,
        new: None,
        freed: &[],
    };
}

/// The schema a write is about to leave in place, for checks that must read its
/// fields as the call leaves them rather than as the store holds them.
#[derive(Clone, Copy)]
struct PendingFields<'a> {
    id: &'a str,
    /// The type it extends once the call lands.
    extends: Option<&'a str>,
    fields: &'a [SchemaField],
}

/// Refuse a relationship whose reverse name is a field a node at its target
/// end already declares (ADR-112 section 5, the other direction): the target's
/// instances would read the one name as both. The target's chain and the types
/// extending it are compared.
///
/// The schema being written is not stored yet, or not as this call leaves it,
/// so it is passed as `pending`: its own fields count in place of the stored
/// ones when it is the target or extends it (directly or through its chain).
async fn reject_reverse_names_declared_as_fields(
    node_service: &Arc<NodeService>,
    relationships: &[crate::models::schema::SchemaRelationship],
    pending: Option<PendingFields<'_>>,
) -> Result<(), MarkdownError> {
    // Fields the stored copy of the pending schema declares that this call
    // leaves out: they no longer clash, so they are not read from the store.
    let mut removed: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(pending) = &pending {
        if let Some(stored) = node_service
            .get_schema_node(pending.id)
            .await
            .map_err(|e| {
                MarkdownError::internal_error(format!("Failed to get schema '{}': {e}", pending.id))
            })?
        {
            removed.extend(
                stored
                    .declared_fields()
                    .map(|f| f.name.clone())
                    .filter(|name| !pending.fields.iter().any(|f| f.name == *name)),
            );
        }
    }
    for rel in relationships {
        if rel.reverse_name.is_empty() {
            continue;
        }
        let clash = match rel.target_type.as_deref() {
            // Read from a node of any type: any declared field of that name clashes.
            None => {
                let mut declared: Vec<(String, String)> = Vec::new();
                for schema in node_service.get_all_schemas().await.map_err(|e| {
                    MarkdownError::internal_error(format!("Failed to read the schemas: {e}"))
                })? {
                    declared.extend(
                        schema
                            .declared_fields()
                            .map(|f| (f.name.clone(), schema.envelope.id.clone())),
                    );
                }
                if let Some(pending) = &pending {
                    declared.extend(
                        pending
                            .fields
                            .iter()
                            .map(|f| (f.name.clone(), pending.id.to_string())),
                    );
                }
                declared
                    .into_iter()
                    .find(|(name, owner)| {
                        *name == rel.reverse_name
                            && !(removed.contains(name)
                                && pending.as_ref().is_some_and(|p| p.id == owner.as_str()))
                    })
                    .map(|(_, owner)| (owner, "any".to_string()))
            }
            Some(target) => {
                let closure = node_service
                    .store()
                    .get_subtype_closure(target)
                    .await
                    .map_err(|e| {
                        MarkdownError::internal_error(format!(
                            "Failed to read the types extending '{target}': {e}"
                        ))
                    })?;
                let (effective, _, _) = resolve_field_owners_or_error(node_service, target).await?;
                let mut declared: Vec<(String, String)> = effective
                    .into_iter()
                    .map(|f| (f.name, target.to_string()))
                    .collect();
                for sub in closure.iter().filter(|id| id.as_str() != target) {
                    if let Some(schema) = node_service.get_schema_node(sub).await.map_err(|e| {
                        MarkdownError::internal_error(format!("Failed to get schema '{sub}': {e}"))
                    })? {
                        declared.extend(
                            schema
                                .declared_fields()
                                .map(|f| (f.name.clone(), sub.clone())),
                        );
                    }
                }
                // Its own fields count when it is the target or sits under it:
                // a node of the pending type is a node at the target's end.
                if let Some(pending) = pending.as_ref().filter(|p| {
                    p.id == target
                        || p.extends
                            .is_some_and(|parent| closure.iter().any(|id| id == parent))
                }) {
                    declared.extend(
                        pending
                            .fields
                            .iter()
                            .map(|f| (f.name.clone(), pending.id.to_string())),
                    );
                }
                declared
                    .into_iter()
                    .find(|(name, owner)| {
                        *name == rel.reverse_name
                            && !(removed.contains(name)
                                && pending.as_ref().is_some_and(|p| p.id == owner.as_str()))
                    })
                    .map(|(_, owner)| (owner, target.to_string()))
            }
        };
        if let Some((owner, target)) = clash {
            return Err(MarkdownError::invalid_params(format!(
                "Relationship '{}' cannot have the reverse name '{}': '{owner}' declares a field \
                 of that name, and {} would read it as both a field and the \
                 relationship. Choose another reverse name.",
                rel.name,
                rel.reverse_name,
                if target == "any" {
                    "any node".to_string()
                } else {
                    format!("a '{target}' node")
                }
            )));
        }
    }
    Ok(())
}

/// Reject a `rename_fields` destination name the schema's `extends` ancestor
/// chain already claims — same-domain (an inherited field) or cross-domain
/// (an inherited relationship).
///
/// `rename_fields` introduces a newly-declared name exactly as `add_fields`/
/// `add_relationships` do, so it needs the same ancestor-chain awareness
/// those paths get via
/// [`validate_no_field_redeclaration`]/[`validate_no_relationship_redeclaration`].
/// `NodeService::rename_schema_field` now checks its destination against the
/// chain-merged effective *field* set too (its own defense-in-depth, for any
/// caller that reaches it directly), but has no relationship awareness at
/// all — a rename colliding with an inherited relationship would still
/// succeed with no error there (permanently shadowing the ancestor's
/// declaration with no way for the caller to detect it). This check runs
/// first, ahead of `rename_schema_field`, so both halves are caught before
/// the data migration runs — not just the relationship half.
/// Takes a bare name rather than a `SchemaField` (what the two functions
/// above take) because the caller has no complete `SchemaField` to hand —
/// `rename_fields` renames an existing field in place, it does not construct
/// a new one — so this mirrors just the name lookup those two do, over the
/// same two resolvers.
///
/// Uses [`NodeService::resolve_field_owners`] (not `resolve_effective_fields`)
/// for the same-domain half specifically so a collision two-or-more scopes up
/// the chain is attributed to the schema that actually declares it, not
/// unconditionally to `parent_id` (the nearest ancestor) — this is new code,
/// not the pre-existing same issue in `validate_no_field_redeclaration`
/// tracked separately.
async fn validate_rename_destination_against_ancestors(
    node_service: &Arc<NodeService>,
    parent_id: &str,
    to: &str,
) -> Result<(), MarkdownError> {
    // Concurrent, not sequential — see `validate_no_field_redeclaration`'s
    // identical `tokio::try_join!` for why.
    let ((inherited_fields, field_owners, _), (_, relationship_owners)) = tokio::try_join!(
        resolve_field_owners_or_error(node_service, parent_id),
        resolve_relationships_or_error(node_service, parent_id)
    )?;
    if let Some(existing) = inherited_fields.iter().find(|f| f.name == to) {
        let declaring_schema = field_owners
            .get(to)
            .map(String::as_str)
            .unwrap_or(parent_id);
        return Err(MarkdownError::invalid_params(format!(
            "rename_fields: destination '{}' is already declared by '{}' (inherited via \
             extends) and cannot be reused — composition is additive only, with no override \
             or narrowing. The inherited field is type '{}'. Choose a different destination \
             name.",
            to, declaring_schema, existing.field_type,
        )));
    }

    if let Some(owner) = relationship_owners.get(to) {
        return Err(MarkdownError::invalid_params(format!(
            "rename_fields: destination '{}' is already declared as a relationship by '{}' \
             (inherited via extends) — composition is additive only across both domains, so a \
             name claimed by either a field or a relationship cannot be reused as the other. \
             Choose a different destination name.",
            to, owner,
        )));
    }

    Ok(())
}

/// Validate the `edgeFields` declared on each relationship.
///
/// Mirrors the node-side `validate_schema_field` enum rule (an enum must
/// declare its values) and adds the two guards an edge enum needs to be
/// trustworthy as a closed vocabulary:
///
/// - `coreValues` is required on an `enum` edge field and rejected on any other
///   type, so a value set can never sit on a field nothing validates against.
/// - a declared `default` must itself be a member of that set, so the schema
///   cannot advertise a value its own value check would reject.
///
/// Note that validating the default is not the same as applying it: nothing
/// fills an omitted edge key in from `default` at write time (edge `required` is
/// likewise unenforced), so an edge created without the key is stored without
/// it. This guard only ensures the declared default is legal if and when
/// something does apply it.
///
/// Enum values must also be unique: a duplicated `value` makes the label
/// ambiguous at display time and silently shadows one of the two entries.
///
/// Unlike `SchemaField`, an edge enum has no `userValues`/`extensible` half —
/// see [`EdgeField::core_values`](nodespace_types::EdgeField::core_values).
fn validate_edge_field_declarations(
    relationships: &[crate::models::schema::SchemaRelationship],
) -> Result<(), MarkdownError> {
    for rel in relationships {
        let Some(edge_fields) = rel.edge_fields.as_deref() else {
            continue;
        };
        for field in edge_fields {
            // A link is a node field's type: no write checks one on an edge.
            if field.field_type == crate::models::SchemaFieldType::Link {
                return Err(MarkdownError::invalid_params(format!(
                    "Edge field '{}' on relationship '{}' has type 'link', which is a node \
                     field type only. Declare the link as a field of the type instead.",
                    field.name, rel.name
                )));
            }
            let is_enum = field.field_type == crate::models::SchemaFieldType::Enum;

            if !is_enum {
                if field.core_values.is_some() {
                    return Err(MarkdownError::invalid_params(format!(
                        "Edge field '{}' on relationship '{}' declares coreValues but has type \
                         '{}'. coreValues is only meaningful on an enum edge field — set \
                         \"type\": \"enum\" or drop coreValues.",
                        field.name, rel.name, field.field_type
                    )));
                }
                continue;
            }

            let values = field.core_values.as_deref().unwrap_or(&[]);
            if values.is_empty() {
                return Err(MarkdownError::invalid_params(format!(
                    "Enum edge field '{}' on relationship '{}' must declare its permitted values \
                     in coreValues, e.g. \"coreValues\": [{{\"value\": \"owner\", \"label\": \
                     \"Owner\"}}]. An enum with no declared values admits nothing.",
                    field.name, rel.name
                )));
            }

            for (i, ev) in values.iter().enumerate() {
                if values[..i].iter().any(|prev| prev.value == ev.value) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Enum edge field '{}' on relationship '{}' declares the value '{}' more \
                         than once in coreValues. Each value must be unique.",
                        field.name, rel.name, ev.value
                    )));
                }
            }

            if let Some(default) = &field.default {
                let Some(default_str) = default.as_str() else {
                    return Err(MarkdownError::invalid_params(format!(
                        "Enum edge field '{}' on relationship '{}' has a default of {}, but an \
                         enum default must be a string naming one of its coreValues.",
                        field.name,
                        rel.name,
                        json_type_name(default)
                    )));
                };
                if !values.iter().any(|ev| ev.value == default_str) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Enum edge field '{}' on relationship '{}' has default '{}', which is not \
                         one of its declared values ({}).",
                        field.name,
                        rel.name,
                        default_str,
                        values
                            .iter()
                            .map(|ev| ev.value.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Reject a relationship declaration that omits `reverseName` or
/// `reverseCardinality`, before serde reports it as a bare `missing field`.
///
/// A relationship is declared once — one `relationship` row between the two
/// schema nodes — but read from both ends, so a declaration that names only
/// the forward half leaves the stored edge half-declared: the target's side
/// had to synthesize a label (`"Invoice (Customer)"` rather than `"Invoices"`)
/// and had no cardinality at all, so nothing downstream could say how many
/// sources may point at a node. Naming the inverse is a modeling decision only
/// the author can make, so it is required rather than derived.
///
/// [`SchemaRelationship`](crate::models::schema::SchemaRelationship) carries
/// both as non-`Option` fields, which is what makes this an invariant every
/// reader can rely on. This check exists because that type-level guarantee
/// alone produces `missing field reverseName` — a message naming the key but
/// not what to put in it. Sibling of [`describe_missing_top_level_keys`]: same
/// reason, one level down. Reported per relationship (by name and array
/// position) so a caller repairing a multi-relationship payload knows which
/// entry to fix.
fn describe_missing_reverse_fields(relationships: &Value) -> Result<(), MarkdownError> {
    let Some(entries) = relationships.as_array() else {
        return Ok(());
    };

    for (index, entry) in entries.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            // A non-object entry is a different mistake; serde reports it with
            // a clearer type error than this function could add.
            continue;
        };

        // Absent, null, and (for the name) blank are the same defect from the
        // caller's side: the reverse half was not supplied. Treat them alike so
        // the repair instruction is the same in every case.
        let mut missing: Vec<&str> = Vec::new();
        match obj.get("reverseName") {
            Some(Value::String(s)) if !s.trim().is_empty() => {}
            _ => missing.push("reverseName"),
        }
        match obj.get("reverseCardinality") {
            Some(Value::String(s)) if !s.trim().is_empty() => {}
            _ => missing.push("reverseCardinality"),
        }
        if missing.is_empty() {
            continue;
        }

        // Reflect the caller's own forward declaration back in the example, so
        // the fix is a two-key addition to the entry they already sent rather
        // than a rewrite of it.
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<relationship>");
        let direction = obj
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("out");
        let cardinality = obj
            .get("cardinality")
            .and_then(Value::as_str)
            .unwrap_or("many");
        // `targetType` is legitimately omitted (an untyped relationship — the
        // documented escape hatch for "the target type doesn't exist yet"), so
        // the message has to read correctly without one rather than printing a
        // placeholder where a type name belongs.
        let target_type = obj.get("targetType").and_then(Value::as_str);
        let target_phrase = match target_type {
            Some(tt) => format!("a '{tt}'"),
            None => "the target".to_string(),
        };
        let target_type_key = match target_type {
            Some(tt) => format!("\"targetType\":\"{tt}\","),
            None => String::new(),
        };
        let missing_phrase = match missing.as_slice() {
            [one] => format!("\"{one}\""),
            _ => "\"reverseName\" and \"reverseCardinality\"".to_string(),
        };

        return Err(MarkdownError::invalid_params(format!(
            "Relationship '{name}' (entry {index}) is missing {missing_phrase}. Every relationship \
             must name the edge from BOTH ends: it is stored once and read from either side, \
             so the target's end needs its own name and cardinality. \"reverseName\" is what \
             this edge is called read from {target_phrase} — a name you choose, plural where \
             that end may hold many (\"invoices\", not \"Invoice (Customer)\") — and \
             \"reverseCardinality\" is \"one\" or \"many\", saying how many '{name}' sources \
             may point at one target. Corrected: \
             {{\"name\":\"{name}\",{target_type_key}\"direction\":\"{direction}\",\
             \"cardinality\":\"{cardinality}\",\"reverseName\":\"...\",\
             \"reverseCardinality\":\"many\"}}."
        )));
    }

    Ok(())
}

/// Whether `s` is one of the two date shapes a `date` field accepts: a bare
/// ISO-8601 calendar date (`2026-03-01`) or an RFC 3339 date-time
/// (`2026-03-01T09:30:00Z`). These are the shapes the CEL date functions
/// (`days_since`, `days_until`, `add_days`) parse.
///
/// The bare date must be zero-padded. chrono's `%Y-%m-%d` also parses
/// `2026-3-1`, but sorting and `gt`/`lt` filters compare date strings
/// lexically, where `2026-3-1` sorts after `2026-12-01`.
pub(crate) fn is_iso_date_or_datetime(s: &str) -> bool {
    (s.len() == 10 && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok())
        || is_rfc3339_datetime(s)
}

/// Whether `s` is an RFC 3339 date-time (`2026-03-01T09:30:00Z`), the shape a
/// `datetime` field accepts.
pub(crate) fn is_rfc3339_datetime(s: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(s).is_ok()
}

/// Name of a JSON value's type, for error messages.
pub(crate) fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// `create_schema` as a tool call: JSON parameters in, JSON result out.
///
/// Decodes with [`parse_create_schema_params`] and runs [`create_schema`].
pub async fn handle_create_schema(
    node_service: &Arc<NodeService>,
    params: Value,
) -> Result<Value, MarkdownError> {
    let output = create_schema(node_service, parse_create_schema_params(params)?).await?;
    serde_json::to_value(&output)
        .map_err(|e| MarkdownError::internal_error(format!("Failed to serialize output: {}", e)))
}

/// Decode `create_schema` parameters from the JSON a caller authored.
///
/// The one decoder for every surface that receives the parameters as JSON
/// (the agent's tool call, the RPC). It reports a malformed entry by position
/// and by what it is missing, which the bare serde error can't.
pub fn parse_create_schema_params(params: Value) -> Result<CreateSchemaParams, MarkdownError> {
    // Locate malformed field entries before serde sees them. Deserializing the
    // whole payload at once reports only the missing key ("missing field
    // `type`") with no indication of WHICH array element is at fault, which
    // leaves an LLM caller unable to repair the call: it re-sends with a
    // different part mutated and degrades the arguments further on each retry.
    describe_malformed_fields(&params, "fields")?;
    // Runs after the per-entry check so a payload wrong in both places reports
    // the field problems first: those are what the caller must rebuild, whereas
    // a missing `name` is a one-key addition to an otherwise-correct call.
    describe_missing_top_level_keys(&params)?;

    // Before serde: a relationship missing its reverse half deserializes to a
    // bare "missing field" naming the key but not what the reverse half is FOR
    // or what value to choose.
    if let Some(relationships) = params.get("relationships") {
        describe_missing_reverse_fields(relationships)?;
    }

    // Runs AFTER both checks, not before: an entry whose every value is null
    // carries no information to validate, but removing it first renumbers the
    // array and makes the positions those checks report point at the wrong
    // entry. `describe_malformed_fields` skips such entries itself and rejects
    // an array made only of them, so by here at least one real field survives.
    let mut params = params;
    drop_empty_field_entries(&mut params, "fields");

    serde_json::from_value(params).map_err(|e| MarkdownError::invalid_params(format!("{e}")))
}

/// Create a custom schema with fields and relationships
///
/// # Tool: create_schema
///
/// Creates a new schema definition from explicit field and relationship
/// definitions. Field names are stored as given (bare, not namespace-prefixed).
/// A name colliding with a reserved core property is reported in `warnings`.
///
/// # Parameters
/// - `name`: Schema name (e.g., "Invoice", "Customer")
/// - `description`: Optional prose summary, stored for semantic discovery only
/// - `fields`: Explicit field definitions
/// - `relationships`: Optional relationship definitions to other schemas
///
/// # Returns
/// - `schema_id`: Generated schema ID (kebab-case)
/// - `fields`: List of created fields
/// - `relationships`: List of created relationships
/// - `warnings`: e.g. a field name shadowing a reserved core property
///
/// # Errors
/// - `INVALID_PARAMS`: If name is empty or `fields` is missing
/// - `INTERNAL_ERROR`: If schema creation fails
pub async fn create_schema(
    node_service: &Arc<NodeService>,
    params: CreateSchemaParams,
) -> Result<CreateSchemaOutput, MarkdownError> {
    if params.name.trim().is_empty() {
        return Err(MarkdownError::invalid_params(
            "name cannot be empty".to_string(),
        ));
    }

    // `fields` absent from the request (`None`) is always an error — the caller
    // never defined what the type holds. `fields: []` (`Some(vec![])`) is always
    // valid: an explicit, deliberate choice such as a relationship-only schema.
    let Some(explicit_fields) = params.fields else {
        return Err(MarkdownError::invalid_params(
            "\"fields\" is required. List every field explicitly, e.g. \
             [{\"name\":\"amount\",\"type\":\"number\"}]. \"description\" is a prose \
             summary only and is not parsed into fields."
                .to_string(),
        ));
    };

    // A type created through this call is the user's own, so every field of it is
    // a user field: `core` is NodeSpace's and `system` is an extension's.
    if let Some(field) = explicit_fields
        .iter()
        .find(|f| f.protection != crate::models::SchemaProtectionLevel::User)
    {
        return Err(MarkdownError::invalid_params(format!(
            "Field '{}' cannot be created with {} protection: the fields of a type created \
             here are user fields.",
            field.name, field.protection
        )));
    }
    let (mut stored_fields, warnings) = warn_reserved_property_names(explicit_fields);
    // A brand-new schema has no existing fields to collide with — every
    // field in this batch is only checked against its own siblings.
    apply_friendly_name_defaults(&[], &mut stored_fields);

    // Get relationships (default to empty)
    let relationships = params.relationships.unwrap_or_default();

    // Generate schema ID. Needed before validation so a relationship targeting
    // the schema this call is creating can be recognised as self-referential.
    let schema_id = crate::services::node_service::normalize_schema_id(&params.name);

    // A core type's id is the registry's. `schema` is the one a plain
    // existence check would miss: it has no schema node to collide with.
    if crate::models::CoreNodeType::from_id(&schema_id).is_some() {
        return Err(MarkdownError::invalid_params(format!(
            "'{}' is a core type; a schema cannot take its name.",
            schema_id
        )));
    }

    // A date node is keyed by its date, so a schema whose id has that shape
    // would share the id space with real date nodes.
    if crate::services::node_service::is_date_node_id(&schema_id) {
        return Err(MarkdownError::invalid_params(format!(
            "'{}' cannot be a schema name: its id '{}' is a date, and date nodes use that id \
             space. Add a letter or a word, such as 'Log {}'.",
            params.name, schema_id, schema_id
        )));
    }

    // Reject reserved relationship names and dangling targetTypes BEFORE the
    // schema node exists, so a bad declaration can't leave a half-created
    // schema behind. (`set_schema_relationships` re-checks reserved names —
    // via the same shared predicate — as the write-path invariant.) A target
    // naming `schema_id` itself is the one case that cannot dangle, so it is
    // accepted here rather than deferred to a post-write check — validation
    // still runs in full before the first write.
    //
    // A name of only punctuation (`"!!!"`) passes the `trim().is_empty()` check
    // above and normalizes to `""`. `create_node_with_parent` rejects that
    // downstream, but an empty `pending_schema_id` would make the exemption
    // vacuously true for `targetType: ""` first, trading the actionable
    // targetType error for a lower-level one. Don't offer an id nothing can
    // resolve.
    let pending_schema_id = (!schema_id.is_empty()).then_some(schema_id.as_str());
    reject_reserved_relationship_names(&relationships)?;
    validate_edge_field_declarations(&relationships)?;
    validate_relationship_targets(node_service, &relationships, pending_schema_id).await?;
    let extends_parent = params
        .extends
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    reject_reverse_names_declared_as_fields(
        node_service,
        &relationships,
        Some(PendingFields {
            id: schema_id.as_str(),
            extends: extends_parent,
            fields: stored_fields.as_slice(),
        }),
    )
    .await?;
    // Cross-domain collision within this SAME schema's own declarations —
    // no extends chain needed to produce the ambiguity ADR-078 exists to
    // prevent, so this runs unconditionally, not just when `extends` is set.
    validate_no_same_schema_field_relationship_collision(&stored_fields, &relationships)?;

    // `extends` (ADR-078). Validated before the schema node exists, like the
    // relationship checks above, so a bad parent can't leave a half-created
    // schema behind. Cycle detection is trivially satisfied at creation time
    // (nothing extends a schema that doesn't exist yet) but runs anyway: the
    // same helper serves `update_schema`, where re-targeting can close a loop.
    if let Some(parent_id) = extends_parent {
        validate_extends_target(node_service, &schema_id, parent_id).await?;
        validate_no_field_redeclaration(node_service, parent_id, &stored_fields).await?;
        validate_no_relationship_redeclaration(node_service, parent_id, &relationships).await?;
        let own_names: Vec<&str> = stored_fields.iter().map(|f| f.name.as_str()).collect();
        reject_names_read_as_relationships(node_service, parent_id, &own_names, ParentChange::NONE)
            .await?;
    }
    validate_structural_rules(
        node_service,
        &schema_id,
        extends_parent,
        &params.children,
        &params.parent,
    )
    .await?;

    // The new schema cannot be looked up yet, so its chain is itself plus
    // the declared parent's.
    let mut own_chain = vec![schema_id.clone()];
    if let Some(parent_id) = extends_parent {
        own_chain.extend(
            node_service
                .resolve_type_chain(parent_id)
                .await
                .map_err(|e| {
                    MarkdownError::internal_error(format!(
                        "Failed to resolve extends chain of '{}': {}",
                        parent_id, e
                    ))
                })?,
        );
    }
    // No mirrors to re-check: nothing can declare an `in` toward a schema
    // that does not exist yet.
    validate_in_declarations_paired(
        node_service,
        &PendingSchema {
            id: &schema_id,
            chain: &own_chain,
            relationships: &relationships,
        },
        false,
    )
    .await?;

    // Check if schema already exists — return a clear error so the agent knows
    // to use create_node instead of retrying create_schema. The rejection
    // carries the existing type's real, rendered definition: without it the
    // agent has no fact to report and fills the gap by describing the fields
    // from the (rejected) call it just made, presenting them as confirmed.
    //
    // A read failure here is propagated rather than swallowed. Treating `Err`
    // as "does not exist" (what `if let Ok(Some(..))` did) sent the call on
    // into a write whose outcome depends on state we just failed to read: it
    // lands on the primary-key violation and surfaces as an opaque internal
    // error naming neither the real problem nor the repair. An unreadable
    // schema table is not evidence of an absent schema.
    let existing_schema = node_service
        .get_schema_node(&schema_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Could not determine whether schema '{}' already exists: {}. \
                 No schema was created.",
                schema_id, e
            ))
        })?;
    if let Some(existing_schema) = existing_schema {
        // Described across its `extends` chain: "describe the type using only
        // the definition above" must not leave out what it inherits.
        let existing_definition = crate::ops::entity_types_block::EntityTypeDescriptor::resolve(
            node_service,
            &existing_schema,
        )
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Schema '{}' already exists and was NOT modified, but its definition could \
                 not be read: {}",
                schema_id, e
            ))
        })?
        .render_line();
        return Err(MarkdownError::already_exists(
            schema_id.clone(),
            format!(
                "Schema '{}' already exists — it was NOT modified, and the fields in this call \
                 were NOT applied. Its actual definition is: {}. Use create_node with \
                 node_type='{}' to create instances. Describe the type using only the definition \
                 above.",
                params.name, existing_definition, schema_id
            ),
        ));
    }

    // Schema properties (description is stored as a child node subtree, and
    // relationship declarations as relationship-table rows — neither lives in
    // properties)
    let description_text = params
        .description
        .clone()
        .unwrap_or_else(|| format!("Schema for {}", params.name));
    let new_schema = SchemaNode {
        is_abstract: params.is_abstract,
        extends: extends_parent.map(str::to_string),
        children: params.children.clone(),
        parent: params.parent.clone(),
        fields: stored_fields,
        relationships,
        title_template: params.title_template.clone(),
        properties_header_summary_template: params.properties_header_summary_template.clone(),
        ..SchemaNode::new(schema_id.clone(), params.name.clone())
    };
    let properties = schema_node::to_properties(&new_schema);

    // Create schema node params — no explicit ID; create_node_with_parent derives it from content
    let schema_node_params = CreateNodeParams {
        id: None,
        node_type: "schema".to_string(),
        content: params.name.clone(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties,
        lifecycle_status: None,
    };

    // ADR-069 §1b/S3: the schema node, its relationship declarations, and its
    // description subtree land in ONE transaction. Previously three
    // independent atomic writes — a failure on the second left a schema node
    // live with zero relationship rows; a failure on the third left it with
    // no description subtree, semantically undiscoverable via embedding
    // search until someone re-ran update_schema with a description. Both are
    // now impossible: any failure here rolls back the whole create.
    // The `extends` edge rides in the same list as the caller's own
    // declarations rather than taking a second write:
    // `set_schema_relationships` is a full replace keyed by name, so a
    // separate call would clobber whichever set went first.
    let relationships_for_tx = schema_node::to_declarations(&new_schema);
    let description_text_for_tx = description_text.clone();
    let node_service_for_tx = Arc::clone(node_service);
    // The same id as `schema_id` above (schema nodes derive their id from
    // content), but this is the one the transaction actually produced rather
    // than the one predicted before the write — so it, not `schema_id`, is
    // what the verification read below looks up. Should the two ever diverge,
    // that read fails loudly against the id nothing was written under, rather
    // than returning a payload whose `schemaId` names a row that isn't there.
    let created_schema_id: String = node_service
        .with_transaction(move |tx| {
            let node_service = Arc::clone(&node_service_for_tx);
            let relationships = relationships_for_tx.clone();
            let description_text = description_text_for_tx.clone();
            Box::pin(async move {
                // create_node_with_parent_in_tx already returns
                // NodeServiceError directly — propagate it as-is rather than
                // flattening to transaction_failed, so a genuine validation
                // failure (InvalidUpdate, UnknownNodeType, ...) stays
                // distinguishable from the transaction machinery itself
                // breaking (ADR-069 §2a). The outer map_err below
                // discriminates on this.
                let created_schema_id = node_service
                    .create_schema_node_in_tx(tx, schema_node_params)
                    .await?;

                if !relationships.is_empty() {
                    node_service
                        .set_schema_relationships_in_tx(tx, &created_schema_id, &relationships)
                        .await?;
                }

                create_description_subtree_in_tx(
                    &node_service,
                    tx,
                    &created_schema_id,
                    &description_text,
                )
                .await
                .map_err(|e| match e {
                    MarkdownError::InvalidParams(msg) => NodeServiceError::invalid_update(msg),
                    other => NodeServiceError::transaction_failed(other.to_string()),
                })?;

                Ok(created_schema_id)
            })
        })
        .await
        .map_err(|e| match e {
            NodeServiceError::InvalidUpdate(_) => MarkdownError::invalid_params(e.to_string()),
            other => MarkdownError::internal_error(format!(
                "Failed to create schema '{}': {}",
                schema_id, other
            )),
        })?;

    // A schema is found by meaning (skill search and the workspace context
    // both search schemas semantically), so the committed schema is queued
    // for embedding. The create ran in a caller-held transaction, which
    // queues nothing itself.
    node_service
        .queue_created_root_for_embedding(
            &created_schema_id,
            crate::models::CoreNodeType::Schema.as_str(),
            false,
        )
        .await;

    // Build the result from the COMMITTED row, not from the request.
    //
    // Everything above this point describes what the caller asked for. Echoing
    // that back as the result makes the payload indistinguishable between a
    // write that landed and one that did not: it reports the requested fields
    // either way, with `is_error=false`, and the agent — correctly trusting its
    // own tool result — tells the user the type exists. That also defeats the
    // caller-side no-op guard, which counts `fields` in the result precisely
    // because a result is supposed to be the executor's report of what it
    // persisted rather than the model's report of what it asked for.
    //
    // A read-back closes that gap by construction: if the schema is not there,
    // this is an error, not a success carrying a fabricated field list.
    let persisted = node_service
        .get_schema_node_verifying(&created_schema_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Schema '{}' was written but could not be read back to confirm: {}. \
                 Do not report it as created — verify with get_node before relying on it.",
                created_schema_id, e
            ))
        })?;

    // `get_schema_node` returns `Ok(None)` for two different facts: the row is
    // absent, or it is present but could not be read as a schema
    // (see the store's warn-and-return-None arm). Asserting the first without
    // checking would repeat this PR's own bug in miniature — claiming more than
    // the read established — and in the damaging direction: told a schema it
    // did commit was "NOT created", an agent retries, the exists-check reads
    // `Ok(None)` too, and the retry runs into the primary-key violation that
    // the exists-check exists to prevent. One raw row read tells them apart.
    //
    // Not covered by packages/core/tests/it/schema_chain_blindness_guard_test.rs's
    // structural guard: this `let persisted = match persisted { ... }`
    // self-referential reshadow is invisible to that scanner by design
    // (its third documented false-negative class — see that file's module
    // doc). The `persisted.fields`/`.relationships` reads below this match
    // are correct — a write-confirmation echo of what was just created,
    // nothing to chain-merge — but aren't structurally protected the way
    // most `get_schema_node` call sites are; review changes here with the
    // same care any ADR-078 extends-chain change needs.
    let persisted = match persisted {
        Some(schema) => schema,
        None => {
            let raw_row_exists = node_service
                .get_node_verifying(&created_schema_id)
                .await
                .map_err(|e| {
                    MarkdownError::internal_error(format!(
                        "Schema '{}' could not be verified after writing: {}. \
                         Do not report it as created.",
                        created_schema_id, e
                    ))
                })?
                .is_some();

            return Err(MarkdownError::internal_error(if raw_row_exists {
                format!(
                    "Schema '{}' was written but cannot be read back as a valid schema — \
                     the stored row is present but unreadable. Do not report it as created, \
                     and do not retry: creating it again will collide with the existing row.",
                    created_schema_id
                )
            } else {
                format!(
                    "Schema '{}' reported a successful write but is not present in the \
                     database afterwards. It was NOT created.",
                    created_schema_id
                )
            }));
        }
    };

    Ok(CreateSchemaOutput {
        schema_id: persisted.envelope.id,
        is_core: persisted.is_core,
        version: persisted.schema_version,
        // The one field still taken from the request, deliberately. A
        // description is not stored on the schema node: it is parsed into a
        // markdown child subtree, so "reading it back" would mean reassembling
        // prose from nodes, which does not round-trip to the input string. The
        // value here is the exact text handed to the subtree write that just
        // committed. Nothing downstream counts or validates it — the no-op
        // guard reads `fields` — so it carries none of the weight that made
        // echoing the field list a defect.
        description: description_text,
        fields: persisted.fields,
        extends: persisted.extends,
        relationships: persisted.relationships,
        warnings: if warnings.is_empty() {
            None
        } else {
            Some(warnings)
        },
    })
}

/// `update_schema` as a tool call: JSON parameters in, JSON result out.
///
/// Decodes with [`parse_update_schema_params`] and runs [`update_schema`].
pub async fn handle_update_schema(
    node_service: &Arc<NodeService>,
    params: Value,
) -> Result<Value, MarkdownError> {
    let output = update_schema(node_service, parse_update_schema_params(params)?).await?;
    serde_json::to_value(&output)
        .map_err(|e| MarkdownError::internal_error(format!("Failed to serialize output: {}", e)))
}

/// Decode `update_schema` parameters from the JSON a caller authored. The
/// counterpart of [`parse_create_schema_params`].
pub fn parse_update_schema_params(params: Value) -> Result<UpdateSchemaParams, MarkdownError> {
    // See `describe_malformed_fields` — locate a bad entry before serde reports
    // only the absent key with no position.
    describe_malformed_fields(&params, "add_fields")?;

    // Same reverse-half check `parse_create_schema_params` runs, on the key
    // that carries new declarations here. A relationship added by an update is
    // a new stored edge and must be named from both ends exactly as one
    // declared at create time.
    if let Some(relationships) = params.get("add_relationships") {
        describe_missing_reverse_fields(relationships)?;
    }

    // `add_fields` is `fields` under another name and takes the same treatment:
    // the model appends an informationless `{"description":null,"name":null}`
    // here too, and failing an otherwise-correct batch over it drives the same
    // degrading-retry loop. `describe_malformed_fields` above already skips
    // these entries, so without this they would reach serde and fail with the
    // bare error that check exists to replace.
    let mut params = params;
    drop_empty_field_entries(&mut params, "add_fields");
    for key in ["add_context_paths", "remove_context_paths"] {
        read_dotted_context_paths(&mut params, key)?;
    }

    serde_json::from_value(params).map_err(|e| MarkdownError::invalid_params(format!("{e}")))
}

/// Let a context path be written in its dotted form (`"spec.decisions"`,
/// `"child_of*"`), the form the CLI's `--path` takes, as well as a list of
/// hops. A path that is a string is replaced by the list it stands for.
///
/// A key that is not a list is left for serde to refuse. A bare string there
/// is one path, not a list of them, and is refused with what to write.
fn read_dotted_context_paths(params: &mut Value, key: &str) -> Result<(), MarkdownError> {
    let Some(value) = params.get_mut(key) else {
        return Ok(());
    };
    if let Some(path) = value.as_str() {
        return Err(MarkdownError::invalid_params(format!(
            "{key} takes a list of paths: write [\"{path}\"]"
        )));
    }
    let Some(entries) = value.as_array_mut() else {
        return Ok(());
    };
    for entry in entries {
        let Some(dotted) = entry.as_str() else {
            continue;
        };
        let path: RelationshipPath = dotted
            .parse()
            .map_err(|e| MarkdownError::invalid_params(format!("{key}: {e}")))?;
        *entry = serde_json::json!(path);
    }
    Ok(())
}

/// Every context path, on any schema, that no longer resolves through the
/// schemas as they now stand: `"<schema id>: <path>"`, in schema order.
async fn stranded_context_paths(
    node_service: &Arc<NodeService>,
) -> Result<Vec<String>, MarkdownError> {
    let schemas = node_service
        .get_all_schemas()
        .await
        .map_err(|e| MarkdownError::internal_error(format!("Failed to read the schemas: {e}")))?;
    let mut stranded = Vec::new();
    for schema in schemas {
        for path in &schema.context_paths {
            match crate::ops::path_ops::resolve_path(node_service, Some(&schema.envelope.id), path)
                .await
            {
                Ok(_) => {}
                Err(e @ crate::ops::path_ops::PathResolveError::Lookup { .. }) => {
                    return Err(MarkdownError::internal_error(e.to_string()));
                }
                Err(_) => stranded.push(format!("{}: {path}", schema.envelope.id)),
            }
        }
    }
    Ok(stranded)
}

/// Check the context paths an update adds and removes (ADR-094 §2), against
/// the schema and the schemas as they stand before the update changes
/// anything.
///
/// A removed path is one this schema itself declares. An added path names at
/// least one relationship, is not already among the type's context paths, and
/// resolves from the type through the schemas: each name against the type the
/// one before it reaches. A path over a relationship the same call adds is
/// therefore refused; the relationship is added first.
async fn validate_context_path_changes(
    node_service: &Arc<NodeService>,
    schema: &SchemaNode,
    params: &UpdateSchemaParams,
) -> Result<(), MarkdownError> {
    let add = params.add_context_paths.as_deref().unwrap_or_default();
    let remove = params.remove_context_paths.as_deref().unwrap_or_default();
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }
    let schema_id = &schema.envelope.id;
    // An added path is checked against the relationships as they stand, so
    // it is not added by a call that also takes relationships away: the path
    // could be checked against one this call removes.
    let takes_relationships_away = params
        .remove_relationships
        .as_ref()
        .is_some_and(|names| !names.is_empty())
        || params.extends.is_some();
    if !add.is_empty() && takes_relationships_away {
        return Err(MarkdownError::invalid_params(
            "add_context_paths cannot be combined with remove_relationships or extends: a \
             context path is checked against the relationships as they stand. Change the \
             relationships first, then add the paths in a second call."
                .to_string(),
        ));
    }
    let in_force = node_service
        .resolve_context_paths(schema_id)
        .await
        .map_err(|e| {
            MarkdownError::internal_error(format!(
                "Failed to resolve the context paths of '{schema_id}': {e}"
            ))
        })?;
    let inherited_from = |path: &RelationshipPath| {
        in_force
            .iter()
            .find(|(known, owner)| known == path && owner != schema_id)
            .map(|(_, owner)| owner.as_str())
    };

    for path in remove {
        if schema.context_paths.contains(path) {
            continue;
        }
        return Err(MarkdownError::invalid_params(match inherited_from(path) {
            Some(owner) => format!(
                "Context path '{path}' is declared by schema '{owner}', which '{schema_id}' \
                 extends: remove it there."
            ),
            None if schema.context_paths.is_empty() => {
                format!("Schema '{schema_id}' declares no context path '{path}': it declares none.")
            }
            None => format!(
                "Schema '{schema_id}' declares no context path '{path}'. It declares: {}.",
                schema
                    .context_paths
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }));
    }

    for (index, path) in add.iter().enumerate() {
        if path.is_empty() {
            return Err(MarkdownError::invalid_params(
                "A context path needs at least one relationship name.".to_string(),
            ));
        }
        if add[..index].contains(path) {
            return Err(MarkdownError::invalid_params(format!(
                "Context path '{path}' is listed twice in add_context_paths."
            )));
        }
        if let Some(owner) = inherited_from(path) {
            return Err(MarkdownError::invalid_params(format!(
                "Context path '{path}' is already in force on '{schema_id}': schema '{owner}', \
                 which it extends, declares it."
            )));
        }
        if schema.context_paths.contains(path) && !remove.contains(path) {
            return Err(MarkdownError::invalid_params(format!(
                "Schema '{schema_id}' already declares the context path '{path}'."
            )));
        }
        crate::ops::path_ops::resolve_path(node_service, Some(schema_id), path)
            .await
            .map_err(|e| match e {
                crate::ops::path_ops::PathResolveError::Lookup { .. } => {
                    MarkdownError::internal_error(format!("Context path '{path}': {e}"))
                }
                refused => {
                    MarkdownError::invalid_params(format!("Context path '{path}': {refused}"))
                }
            })?;
    }

    let kept = schema
        .context_paths
        .iter()
        .filter(|path| !remove.contains(path))
        .count();
    let limit = crate::ops::node_context_ops::MAX_CONTEXT_PATHS;
    if kept + add.len() > limit {
        return Err(MarkdownError::invalid_params(format!(
            "Schema '{schema_id}' would declare {} context paths; a schema declares at most \
             {limit}.",
            kept + add.len()
        )));
    }
    Ok(())
}

/// Update a schema with multiple changes
///
/// # Tool: update_schema
///
/// Batch update a schema's fields and relationships. Useful when making
/// multiple changes at once. Relationship changes are persisted as
/// relationship-table declaration edges (see `crate::models::schema`);
/// removing a declaration that live instance edges depend on is rejected.
///
/// # Parameters
/// - `schema_id`: ID of the schema to update
/// - `add_fields`: Fields to add
/// - `remove_fields`: Field names to remove
/// - `add_relationships`: Relationships to add
/// - `remove_relationships`: Relationship names to remove (soft-delete)
/// - `description`: New description (optional)
pub async fn update_schema(
    node_service: &Arc<NodeService>,
    params: UpdateSchemaParams,
) -> Result<SchemaUpdateOutput, MarkdownError> {
    update_schema_as(node_service, params, FieldDeclarer::User).await
}

/// Who is declaring the fields an `update_schema` call adds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldDeclarer {
    /// The agent, the UI or the CLI: a field it adds is a `user` field.
    User,
    /// The code of an extension, declaring state it maintains itself: a field
    /// it adds is a `system` field.
    Extension,
}

/// Declare `fields` as `system` custom fields of the built-in type
/// `schema_id`, from an extension's own code (ADR-112 section 12, ADR-082).
///
/// The one path a `system` field is declared by. The agent's `update_schema`,
/// the UI and the CLI refuse a `system` field in `add_fields`, and none of them
/// can change or remove one once declared (`system` protection), so a field
/// declared here is only the extension's to maintain. Its values are written
/// through [`NodeService::maintaining_system_fields`].
///
/// Declaring a field that is already declared on the type with the same name and
/// type, as `system`, changes nothing, so an extension may declare at every bind. A
/// name any schema in the type's chain already declares otherwise (a core
/// field, a user's custom field, a relationship) is refused with the
/// collision named, and nothing is declared; the extension reports it instead
/// of taking the database over.
pub async fn declare_system_custom_fields(
    node_service: &Arc<NodeService>,
    schema_id: &str,
    fields: Vec<SchemaField>,
) -> Result<(), MarkdownError> {
    let schema = node_service
        .get_schema_node(schema_id)
        .await
        .map_err(|e| MarkdownError::internal_error(format!("Failed to get schema: {e}")))?
        .ok_or_else(|| schema_not_found(schema_id))?;
    if !schema.is_core {
        return Err(MarkdownError::invalid_params(format!(
            "Schema '{schema_id}' is user-defined and has no custom_fields: an extension keeps \
             state on a built-in type"
        )));
    }
    let mut to_add = Vec::new();
    for field in fields {
        if field.protection != crate::models::SchemaProtectionLevel::System {
            return Err(MarkdownError::invalid_params(format!(
                "Field '{}' must be declared with system protection",
                field.name
            )));
        }
        match schema.custom_fields.iter().find(|f| f.name == field.name) {
            // Declared already under the same name and type: the extension is
            // taking over a database it declared in before, whatever else its
            // declaration says today, which the schema keeps as it was.
            Some(existing)
                if existing.protection == crate::models::SchemaProtectionLevel::System
                    && existing.field_type == field.field_type =>
            {
                continue
            }
            _ => to_add.push(field),
        }
    }
    if to_add.is_empty() {
        return Ok(());
    }
    update_schema_as(
        node_service,
        UpdateSchemaParams {
            schema_id: schema_id.to_string(),
            add_fields: Some(to_add),
            ..Default::default()
        },
        FieldDeclarer::Extension,
    )
    .await
    .map(|_| ())
}

/// The refusal of an update to a type that does not exist.
///
/// A type exists only once its creation succeeded, so a creation that was
/// refused left nothing behind, and the caller that goes on to update the type
/// it took for made needs to hear that the way on is to create it.
fn schema_not_found(schema_id: &str) -> MarkdownError {
    MarkdownError::invalid_params(format!(
        "Schema '{schema_id}' not found: no type has that id. A type exists only once its \
         creation succeeds, so a creation that was refused stored nothing; create the type \
         first, then update it."
    ))
}

async fn update_schema_as(
    node_service: &Arc<NodeService>,
    mut params: UpdateSchemaParams,
    declarer: FieldDeclarer,
) -> Result<SchemaUpdateOutput, MarkdownError> {
    // `extends`/`extended_by` must not be removable through the generic
    // by-name path — see `reject_reserved_relationship_removal_names`. The
    // dedicated `extends` parameter above is the only way to change that
    // edge, and it can only re-target it, never clear it.
    if let Some(ref remove_names) = params.remove_relationships {
        reject_reserved_relationship_removal_names(remove_names)?;
    }

    // --- Phase 0: Verify schema exists, validate renames, run play impact check ---
    // Schema existence is verified upfront so rename/play validation errors are reported
    // before any mutations execute. The fetched schema is also the pre-mutation snapshot the
    // protection-level and grammar checks below validate `remove_fields`/`rename_fields`
    // against, before the renames are applied in memory or anything is written.
    let schema_before = node_service
        .get_schema_node(&params.schema_id)
        .await
        .map_err(|e| MarkdownError::internal_error(format!("Failed to get schema: {}", e)))?
        .ok_or_else(|| schema_not_found(&params.schema_id))?;

    // Before any rename is applied: a refused `extends` or `abstract` must
    // not leave the call half-applied.
    validate_type_system_changes(node_service, &schema_before, &params).await?;
    // Likewise ahead of the renames: a refused context path leaves nothing renamed.
    validate_context_path_changes(node_service, &schema_before, &params).await?;

    // Before any mutation, like the reserved-name check above: a name this
    // schema does not declare itself would otherwise remove nothing, silently.
    if let Some(ref remove_names) = params.remove_relationships {
        reject_undeclared_relationship_removals(node_service, &params.schema_id, remove_names)
            .await?;
    }

    // Validate renames before executing any mutations (including the play guard below)
    if let Some(ref renames) = params.rename_fields {
        let mut seen_sources = std::collections::HashSet::new();
        let mut seen_destinations = std::collections::HashSet::new();
        for rename in renames {
            if rename.from.trim().is_empty() || rename.to.trim().is_empty() {
                return Err(MarkdownError::invalid_params(
                    "rename_fields entries must have non-empty 'from' and 'to'".to_string(),
                ));
            }
            // `from == to` is legal exactly when it carries a `friendly_name`
            // — a display-only rename that changes the label without
            // migrating data (see `FieldRename`'s doc comment). With no
            // `friendly_name`, `from == to` changes nothing and is rejected
            // as before.
            if rename.from == rename.to && rename.friendly_name.is_none() {
                return Err(MarkdownError::invalid_params(format!(
                    "rename_fields: 'from' and 'to' are the same with no 'friendly_name' \
                     given, so this entry would change nothing: '{}'",
                    rename.from
                )));
            }
            if !seen_sources.insert(&rename.from) {
                return Err(MarkdownError::invalid_params(format!(
                    "rename_fields: duplicate source field name '{}'",
                    rename.from
                )));
            }
            if !seen_destinations.insert(&rename.to) {
                return Err(MarkdownError::invalid_params(format!(
                    "rename_fields: duplicate destination field name '{}'",
                    rename.to
                )));
            }
        }
    }

    // --- Phase 0: Reject mutations that touch a Core/System-protected field ---
    //
    // `SchemaField` carries a protection level, and `SchemaNode::can_delete_field`
    // / `can_modify_field` exist to enforce it — a Core/System field (e.g.
    // `task.status`) must never be deletable or renameable by a caller. Neither
    // was ever consulted on this path: `remove_fields` below deletes by name
    // alone, and `rename_schema_field` rekeys by name alone, so either could
    // permanently strip a protected field from a core schema with no recovery
    // path through the API.
    //
    // Checked here, against `schema_before` (the schema as it stood before this
    // call touched anything), and before any rename is applied: a
    // rename migrates every existing node's property data, so validating the
    // whole batch upfront — rather than per entry as it is applied — keeps a
    // batch with one bad entry from
    // partially applying before the rejection is returned.
    if let Some(ref remove_names) = params.remove_fields {
        for name in remove_names {
            if let Some(field) = schema_before.get_field(name) {
                if !schema_before.can_delete_field(name) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Field '{}' on schema '{}' is {}-protected and cannot be removed — \
                         only User-protected fields may be removed via update_schema. Core \
                         and System fields are immutable through this API.",
                        name, params.schema_id, field.protection
                    )));
                }
            }
        }
    }

    if let Some(ref renames) = params.rename_fields {
        // Relationships as they'll stand once this SAME call's own
        // `remove_relationships` applies — not `schema_before`'s raw
        // snapshot, which would still show a name this call is
        // simultaneously freeing as colliding. `remove_relationships`
        // itself is applied later, to a separately-cloned list;
        // this recomputes just the piece the checks below need, ahead of
        // any mutation. Computed once for the whole batch: it doesn't vary
        // per rename entry.
        let relationships_before_rename: Vec<crate::models::schema::SchemaRelationship> =
            schema_before
                .relationships
                .iter()
                .filter(|r| {
                    !params
                        .remove_relationships
                        .as_ref()
                        .is_some_and(|names| names.contains(&r.name))
                })
                .cloned()
                .collect();

        // The ancestor a rename destination must be checked against once
        // this call completes: the NEW parent when this same call also
        // retargets `extends` (checking the OLD one would validate against
        // a parent this schema is simultaneously leaving), otherwise the
        // schema's current declared parent. Also computed once — the same
        // ancestor applies to every entry in the batch.
        //
        // Deferring entirely when `extends` is set — mirroring how
        // `current_ancestor_for_additive_check` defers to the retarget
        // block for `add_fields`/`add_relationships` — would leave the
        // destination unchecked here. And trusting `params.extends` outright is equally unsafe:
        // a target that doesn't exist (or is self-referential, or would
        // close a cycle) resolves to an empty ancestor chain rather than
        // erroring (a missing schema "contributes nothing" to
        // `resolve_field_owners`/`resolve_relationships`, per their own
        // doc comments), so an invalid target would let the rename pass
        // unchecked here and only be caught by the retarget block's own
        // `validate_extends_target` call much later, once the renames are
        // already applied in memory. Validating the target's
        // existence/self-reference/cycle here first closes that gap; the
        // retarget block re-validates it again when it actually applies
        // the edge, which is redundant but harmless (a pure read, not a
        // write).
        //
        // Gated on `params.extends` being `Some` AT ALL — not on whether
        // it's non-blank after trimming, and not on whether this batch
        // contains an identity rename. The check applies to EVERY
        // entry in `renames`, not just identity ones: a display-only
        // rename (`from == to` with `friendlyName`) changes the stored
        // definition too. A
        // blank `extends` value is exactly what `validate_extends_target`
        // itself rejects — mirroring the later retarget block, which
        // passes the trimmed value straight through with no emptiness
        // pre-filter of its own — so pre-filtering it out here would
        // silently treat it as "no retarget, fall back to the old parent"
        // and let the rename through before that rejection ever runs.
        let rename_ancestor: Option<String> = if let Some(ref new_parent) = params.extends {
            let new_parent = new_parent.trim();
            validate_extends_target(node_service, &params.schema_id, new_parent).await?;
            Some(new_parent.to_string())
        } else {
            schema_before.extends.clone()
        };

        for rename in renames {
            if let Some(field) = schema_before.get_field(&rename.from) {
                if !schema_before.can_modify_field(&rename.from) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Field '{}' on schema '{}' is {}-protected and cannot be renamed or \
                         relabeled — only User-protected fields may be modified via \
                         update_schema. Core and System fields are immutable through this API.",
                        rename.from, params.schema_id, field.protection
                    )));
                }
            }

            // The destination name's grammar must be rejected here too, before
            // the renames are applied — not left to the final schema
            // validation, which runs only after the rename has been applied
            // in memory and would report a duplicate or odd name instead of
            // this one.
            crate::behaviors::validate_schema_field_name(&rename.to).map_err(|e| {
                MarkdownError::invalid_params(format!(
                    "rename_fields: invalid destination name '{}': {}",
                    rename.to, e
                ))
            })?;

            // ADR-078 cross-domain (and same-domain) collision check for the
            // destination name — same reasoning as the grammar check just
            // above: this must run here, before the renames are applied.
            // `rename_schema_field` checks `to` against its own chain-merged
            // effective *field* set (own fields plus ancestors'), but has no
            // relationship awareness at all, so left unchecked here a rename
            // colliding with an inherited relationship would succeed with no
            // error (permanent, undetectable corruption), and one colliding
            // with this schema's own relationship would migrate every node's
            // data and rewrite the schema BEFORE any later check could catch
            // it. Skipped for a display-only rename (`from == to`): that
            // introduces no new name, so there is nothing new to collide.
            if rename.from != rename.to {
                // Same-schema collision — routes through the same shared
                // check `create_schema`/`add_fields`/`add_relationships` all
                // use, via a synthetic single-field slice (a rename has no
                // complete `SchemaField` to hand; only the name matters
                // here).
                let synthetic_field = SchemaField {
                    name: rename.to.clone(),
                    ..Default::default()
                };
                validate_no_same_schema_field_relationship_collision(
                    std::slice::from_ref(&synthetic_field),
                    &relationships_before_rename,
                )?;

                // Also check against a relationship or field THIS SAME call
                // adds via `add_relationships`/`add_fields`. Both sections
                // run after the renames are folded in, so a
                // destination colliding only with a same-call addition —
                // not anything pre-existing — would otherwise reach only
                // the end-of-function same-schema check, with a less specific message.
                if let Some(ref add_rels) = params.add_relationships {
                    if let Some(rel) = add_rels.iter().find(|r| r.name == rename.to) {
                        return Err(MarkdownError::invalid_params(format!(
                            "rename_fields: destination '{}' collides with a relationship '{}' \
                             this same call also adds (targets '{}') — a name must resolve \
                             unambiguously as either a field or a relationship, never both. \
                             Choose a different destination name, or make the rename and the \
                             addition two separate calls.",
                            rename.to,
                            rel.name,
                            rel.target_type.as_deref().unwrap_or("*"),
                        )));
                    }
                }
                if let Some(ref add_fields) = params.add_fields {
                    if add_fields.iter().any(|f| f.name == rename.to) {
                        return Err(MarkdownError::invalid_params(format!(
                            "rename_fields: destination '{}' collides with a field this same \
                             call also adds via add_fields. Choose a different destination \
                             name, or make the rename and the addition two separate calls.",
                            rename.to,
                        )));
                    }
                }

                // Against the chain this call leaves: the parent it takes, and
                // without the relationships it removes by name.
                reject_names_read_as_relationships(
                    node_service,
                    &params.schema_id,
                    &[rename.to.as_str()],
                    ParentChange {
                        old: schema_before.extends.as_deref(),
                        new: params.extends.as_deref().map(str::trim),
                        freed: params.remove_relationships.as_deref().unwrap_or(&[]),
                    },
                )
                .await?;

                if let Some(ref parent) = rename_ancestor {
                    validate_rename_destination_against_ancestors(node_service, parent, &rename.to)
                        .await?;
                }
            }
        }
    }

    // --- Phase 0: Keep a custom field's declaration inside what a caller may write ---
    //
    // A name that equals a declared field or relationship anywhere in the
    // chain is refused by the redeclaration checks below, in both directions
    // (ADR-112 section 5). What is checked here is the declaration itself: a
    // caller adds fields with the protection a caller may give (`core` is
    // NodeSpace's own and `system` is an extension's, declared by its code,
    // never through this path).
    let allowed = match declarer {
        FieldDeclarer::User => crate::models::SchemaProtectionLevel::User,
        FieldDeclarer::Extension => crate::models::SchemaProtectionLevel::System,
    };
    for field in params.add_fields.iter().flatten() {
        if field.protection != allowed {
            return Err(MarkdownError::invalid_params(match declarer {
                FieldDeclarer::User => format!(
                    "Field '{}' cannot be added to schema '{}' with {} protection: a field \
                     added through update_schema is a user field, and only user protection is \
                     given. (A system field is declared by the code of the extension that \
                     maintains it; core fields are the ones NodeSpace ships.)",
                    field.name, params.schema_id, field.protection
                ),
                FieldDeclarer::Extension => format!(
                    "Field '{}' of schema '{}' must be declared with system protection, not {}.",
                    field.name, params.schema_id, field.protection
                ),
            }));
        }
    }
    // A built-in type's custom field is stored beside its core fields in the
    // type's bucket, so a name an envelope key or a type's bucket already uses
    // would be read as that instead (ADR-112 section 5).
    if schema_before.is_core {
        let renamed_to = params
            .rename_fields
            .iter()
            .flatten()
            .filter(|r| r.from != r.to)
            .map(|r| r.to.as_str());
        for name in params
            .add_fields
            .iter()
            .flatten()
            .map(|f| f.name.as_str())
            .chain(renamed_to)
        {
            reject_reserved_custom_field_name(node_service, name).await?;
        }
    }

    // --- Phase 0: Reject a rename the title template would be left naming ---
    //
    // A rename rekeys the field and its data, and the schema is validated
    // against the template it has stored, not the one this call sets. A
    // template that still names the old key is refused then, after the
    // rekey has begun. Checked here, so the call changes nothing, and says
    // what does work: a template that does not name the field, then the
    // rename, then the template with the new name.
    if let Some(ref renames) = params.rename_fields {
        if let Some(template) = schema_before.title_template.as_deref() {
            for rename in renames.iter().filter(|r| r.from != r.to) {
                if template.contains(&format!("{{{}}}", rename.from)) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Field '{}' is named by the title template \"{template}\" and cannot \
                         be renamed to '{}' while it is. Set 'title_template' to one that does \
                         not name it, rename the field, then set 'title_template' with the new \
                         name.",
                        rename.from, rename.to
                    )));
                }
            }
        }
    }

    // --- Phase 0: Reject a removal the title template would be left naming ---
    //
    // The schema is validated after the write against the template this call
    // leaves it with: the one it sets, or the stored one when it sets none.
    // Refused here so that a caller is not first asked to agree to a removal
    // that the validation would then refuse outright.
    if let Some(ref remove_names) = params.remove_fields {
        let template = params
            .title_template
            .as_deref()
            .or(schema_before.title_template.as_deref());
        if let Some(template) = template {
            // A name this call also supplies again, by an addition or a
            // rename, is still declared afterwards: that is how a templated
            // field's type is changed.
            let supplied = |name: &String| {
                params.add_fields.iter().flatten().any(|f| &f.name == name)
                    || params.rename_fields.iter().flatten().any(|r| &r.to == name)
            };
            for name in remove_names.iter().filter(|name| !supplied(name)) {
                if template.contains(&format!("{{{name}}}")) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Field '{name}' is named by the title template \"{template}\" and \
                         cannot be removed while it is. Set 'title_template' to one that does \
                         not name it, in this call or before it."
                    )));
                }
            }
        }
    }

    // --- Phase 0: Hold a change that active plays or saved queries depend on ---
    //
    // Last of the refusals ahead of the renames being applied, so a call is never asked to agree
    // to a change that is then refused outright, and one refusal carries
    // everything that needs agreeing: `force` is the one agreement.
    //
    // Active plays: only removals and renames can invalidate a Play's
    // references; adding a field, an enum value or a relationship provably
    // cannot, and must not make every user pass `force=true` to extend a type
    // a core Play happens to trigger on (ADR-079).
    let change_kind = if params.remove_fields.as_ref().is_some_and(|f| !f.is_empty())
        || params.rename_fields.as_ref().is_some_and(|f| !f.is_empty())
        || params
            .remove_relationships
            .as_ref()
            .is_some_and(|r| !r.is_empty())
        // Re-pointing `extends` is destructive even though it adds no syntax:
        // the previous parent's fields leave the effective field set, so a
        // Play reading an inherited field stops resolving it (ADR-078).
        || params.extends.is_some()
    {
        crate::playbook::validation::SchemaChangeKind::Destructive
    } else {
        crate::playbook::validation::SchemaChangeKind::Additive
    };

    let affected = crate::playbook::validation::check_schema_change_impact(
        &params.schema_id,
        change_kind,
        node_service,
    )
    .await
    .map_err(|e| MarkdownError::internal_error(format!("Impact analysis failed: {}", e)))?;

    // Definitions that name a field a removal or an identity rename takes
    // away (ADR-100 §5). A relabel keeps the key. The title templates that
    // name it are refused above and are not listed, since `force` could not
    // let them through.
    let mut named: Vec<String> = Vec::new();
    let mut searched: Vec<String> = Vec::new();
    if !params.force {
        let mut changed: Vec<&str> = params
            .remove_fields
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        changed.extend(
            params
                .rename_fields
                .iter()
                .flatten()
                .filter(|rename| rename.from != rename.to)
                .map(|rename| rename.from.as_str()),
        );
        if !changed.is_empty() {
            let found = field_references::find_field_references(node_service, &params.schema_id)
                .await
                .map_err(|e| {
                    MarkdownError::internal_error(format!(
                        "Looking up what names the field failed: {e}"
                    ))
                })?;
            let holding: Vec<_> = found
                .references
                .iter()
                .filter(|r| {
                    r.kind != field_references::ReferenceKind::TitleTemplate
                        && changed.contains(&r.field.as_str())
                })
                .collect();
            named = holding
                .iter()
                .take(FIELD_CHANGE_REFERENCES_SHOWN)
                .map(|r| {
                    let kind = match r.kind {
                        field_references::ReferenceKind::SavedQuery => "saved query",
                        field_references::ReferenceKind::Play => "play",
                        field_references::ReferenceKind::TitleTemplate => "title template",
                    };
                    format!("{kind} \"{}\" ({}, field `{}`)", r.title, r.place, r.field)
                })
                .collect();
            let more = holding.len().saturating_sub(FIELD_CHANGE_REFERENCES_SHOWN);
            if more > 0 {
                named.push(format!("{more} more"));
            }
            if !named.is_empty() {
                searched = found.searched;
            }
        }
    }

    if !params.force && (!affected.is_empty() || !named.is_empty()) {
        // What names the field is the first sentence, whole: a failure notice
        // shown to a user keeps only that sentence.
        let mut message = String::from("Not applied: this change ");
        if !named.is_empty() {
            message.push_str(&format!(
                "would leave {} naming a field that is gone",
                named.join("; ")
            ));
        }
        if !affected.is_empty() {
            if !named.is_empty() {
                message.push_str(", and it ");
            }
            let names: Vec<String> = affected.iter().map(|a| a.to_string()).collect();
            message.push_str(&format!(
                "would affect {} active play(s): {}",
                affected.len(),
                names.join("; ")
            ));
        }
        message.push('.');
        if !searched.is_empty() {
            message.push_str(&format!(" Searched: {}.", searched.join("; ")));
        }
        message.push_str(
            " Tell the user what is affected and, once they agree, repeat the call with force=true.",
        );
        return Err(MarkdownError::needs_agreement(message));
    }

    let affected_names: Option<Vec<String>> = if !affected.is_empty() {
        Some(
            affected
                .iter()
                .map(|a| format!("{} ({})", a.play_name, a.play_id))
                .collect(),
        )
    } else {
        None
    };

    // --- Phase 1: Apply renames to an in-memory copy of the schema ---
    //
    // Nothing is written here. Every refusal below judges the schema as the
    // renames leave it, and the storage-key renames themselves (which migrate
    // node property data) run inside the write-group transaction further down,
    // so a call refused at any point leaves the schema and its instances
    // exactly as they were.
    let fields_renamed = params.rename_fields.as_ref().map_or(0, Vec::len);
    let mut schema = node_service
        .get_schema_node(&params.schema_id)
        .await
        .map_err(|e| MarkdownError::internal_error(format!("Failed to get schema: {}", e)))?
        .ok_or_else(|| schema_not_found(&params.schema_id))?;
    // On a built-in schema the field operations address `custom_fields`
    // (ADR-112 section 4), and `add_field_values` may extend a field of either
    // list. The whole call is judged over one list holding both, and the two
    // are told apart again where the schema is written: a name is custom when
    // it was custom before the call or this call adds it.
    let mut custom_names: std::collections::HashSet<String> = schema
        .custom_fields
        .iter()
        .map(|f| f.name.clone())
        .collect();
    if schema.is_core {
        for rename in params.rename_fields.iter().flatten() {
            if rename.from != rename.to && custom_names.remove(&rename.from) {
                custom_names.insert(rename.to.clone());
            }
        }
        for name in params.remove_fields.iter().flatten() {
            custom_names.remove(name);
        }
        custom_names.extend(params.add_fields.iter().flatten().map(|f| f.name.clone()));
    }
    let custom_fields = std::mem::take(&mut schema.custom_fields);
    schema.fields.extend(custom_fields);
    // The schema as stored: the starting point for the in-transaction data
    // migration of identity renames.
    let schema_as_stored = schema.clone();
    let new_parent_trimmed: Option<String> =
        params.extends.as_deref().map(|p| p.trim().to_string());
    let freed_relationships: Vec<String> = params.remove_relationships.clone().unwrap_or_default();
    let mut identity_renames: Vec<(String, String)> = Vec::new();
    if let Some(ref renames) = params.rename_fields {
        for rename in renames {
            if !schema.fields.iter().any(|f| f.name == rename.from) {
                return Err(MarkdownError::invalid_params(format!(
                    "Field rename failed: Field '{}' not found in schema '{}'",
                    rename.from, params.schema_id
                )));
            }
            if rename.from != rename.to {
                // The schema's own fields as earlier entries in this call
                // left them; ancestors' and descendants' fields are checked
                // inside the transaction.
                if schema.fields.iter().any(|f| f.name == rename.to) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Field '{}' already exists in schema '{}' (declared by '{}' — own \
                         field or inherited via extends); cannot rename to an existing field",
                        rename.to, params.schema_id, params.schema_id
                    )));
                }
                identity_renames.push((rename.from.clone(), rename.to.clone()));
                for field in schema.fields.iter_mut().filter(|f| f.name == rename.from) {
                    field.name = rename.to.clone();
                }
            }
            // A display-only entry always carries a label (checked in Phase
            // 0); an identity rename carries one optionally, applied after
            // the rename since a rename alone leaves the label as stored.
            if let Some(ref friendly_name) = rename.friendly_name {
                let resolved = crate::services::node_service::schema::resolve_field_friendly_name(
                    &schema.fields,
                    &rename.to,
                    friendly_name,
                );
                for field in schema.fields.iter_mut().filter(|f| f.name == rename.to) {
                    field.friendly_name = resolved.clone();
                }
            }
        }
    }

    // Relationship removals are resolved here, ahead of field processing, so
    // `relationships` reflects them by the time the "Process relationships"
    // section and the `extends` re-target block below build the final
    // declaration list. `remove_relationships` can no longer drop THIS
    // call's own `extends` declaration — see
    // `reject_reserved_relationship_removal_names`, applied above before any
    // mutation runs — so unlike ordinary removals, an `extends` removal is
    // never in play here; the dedicated `extends` parameter is the only way
    // to change that edge. `add_relationships` itself is still folded in
    // later, in its own "Process relationships" section below — nothing
    // before that section depends on the ADDED relationships, only on
    // removals.
    let mut relationships = schema.relationships.clone();
    let mut relationships_removed = 0;
    if let Some(remove_names) = &params.remove_relationships {
        let before = relationships.len();
        relationships.retain(|r| !remove_names.contains(&r.name));
        relationships_removed = before - relationships.len();
    }

    // The extends parent this call's OWN field/relationship additions must
    // be checked against (ADR-078 additive-only). `None` when this same call
    // is ALSO re-targeting `extends`: that path re-checks the full merged
    // field/relationship lists against the NEW parent further down, so
    // checking against the old parent here would be redundant at best, and
    // wrong if the call is deliberately moving away from a parent an
    // addition happens to collide with. Otherwise, the parent as declared on
    // this schema — `remove_relationships` (just applied above) cannot have
    // changed it, since dropping `extends` through that path is rejected.
    let current_ancestor_for_additive_check: Option<String> = if params.extends.is_none() {
        schema.extends.clone()
    } else {
        None
    };

    // Process fields
    let mut fields = schema.fields.clone();
    let mut fields_added = 0;
    let mut fields_removed = 0;

    if let Some(remove_names) = &params.remove_fields {
        let before = fields.len();
        fields.retain(|f| !remove_names.contains(&f.name));
        fields_removed = before - fields.len();
    }

    if let Some(ref mut add_fields) = params.add_fields {
        // Check for duplicates before adding
        for field in add_fields.iter() {
            if fields.iter().any(|f| f.name == field.name) {
                return Err(MarkdownError::invalid_params(format!(
                    "Field '{}' already exists in schema '{}'",
                    field.name, params.schema_id
                )));
            }
        }
        // Also reject a field this schema would inherit via an
        // already-declared `extends` edge (ADR-078) — the same additive-only
        // rule `validate_no_field_redeclaration` enforces at schema creation
        // and at `extends` re-target, closing the gap where a later,
        // separate `add_fields`-only call on an already-extending schema
        // could otherwise silently redeclare an inherited field.
        if let Some(ref parent) = current_ancestor_for_additive_check {
            validate_no_field_redeclaration(node_service, parent, add_fields).await?;
        }
        // And the other direction: a type already extending this schema must
        // not declare the name.
        let added: Vec<&str> = add_fields.iter().map(|f| f.name.as_str()).collect();
        validate_no_subtype_redeclaration(node_service, &params.schema_id, &added, &[]).await?;
        reject_names_read_as_relationships(
            node_service,
            &params.schema_id,
            &added,
            ParentChange {
                old: schema.extends.as_deref(),
                new: new_parent_trimmed.as_deref(),
                freed: &freed_relationships,
            },
        )
        .await?;
        // Write-boundary friendly_name defaulting, with the current field
        // set (existing + removals already applied) as collision context —
        // see `apply_friendly_name_defaults`.
        apply_friendly_name_defaults(&fields, add_fields);
        fields_added = add_fields.len();
        fields.extend(add_fields.clone());
    }

    // --- `add_field_values`: append to an existing field's `user_values` ---
    //
    // A separate gate from `can_modify_field`/`can_delete_field`: those both
    // require `protection == User`, which would permanently block exactly the
    // field this operation exists to extend (`task.status` is `protection:
    // Core`). `add_field_values` is gated purely on `extensible`, independent
    // of `protection` — see ADR-076 "Why this can't reuse existing protection
    // machinery".
    let mut field_values_added = 0;
    if let Some(ref additions) = params.add_field_values {
        // A field is "inherited" if an ANCESTOR declares it — not merely if
        // this schema's own list currently lacks it.
        //
        // The distinction is load-bearing. Extending an inherited field
        // stores the extension on this schema (see `extend_inherited_field`), so
        // an "absent from my own fields" test would report it as no longer
        // inherited on the very next call, and a second extension would take
        // the own-field path and escape the `maps_to` requirement entirely.
        // Asking the ancestors stays true however many times the field is
        // extended.
        //
        // Resolved once, ahead of the loop, and only when the schema actually
        // extends something.
        let inherited_fields: Vec<SchemaField> = match &schema.extends {
            Some(parent) => resolve_effective_fields(node_service, parent).await?,
            None => Vec::new(),
        };

        reject_descendant_value_collisions(node_service, &params.schema_id, additions).await?;

        for addition in additions {
            // Extending an INHERITED field's vocabulary (ADR-078). The field
            // is not in `fields` at all, so it cannot be mutated in place —
            // the added values are validated here and then stored on this
            // schema as its own declaration of that field, listing only the
            // new values: the inherited ones are read from the ancestors.
            if let Some(inherited) = inherited_fields
                .iter()
                .find(|f| f.name == addition.field)
                .cloned()
            {
                reject_values_added_to_a_system_field(&inherited, &params.schema_id)?;
                let added =
                    extend_inherited_field(&params.schema_id, inherited, addition, &mut fields)?;
                field_values_added += added;
                continue;
            }

            let Some(field) = fields.iter_mut().find(|f| f.name == addition.field) else {
                return Err(MarkdownError::invalid_params(format!(
                    "Field '{}' not found in schema '{}'",
                    addition.field, params.schema_id
                )));
            };

            reject_values_added_to_a_system_field(field, &params.schema_id)?;
            if field.extensible != Some(true) {
                return Err(MarkdownError::invalid_params(format!(
                    "Field '{}' on schema '{}' is not extensible — add_field_values only \
                     applies to fields declared with extensible: true.",
                    addition.field, params.schema_id
                )));
            }

            // `user_values`/`core_values` are only ever read by
            // `get_enum_values`/`get_enum_value_strings` (`schema_node.rs`),
            // which both gate on the field being an `enum` — appending to
            // `user_values` on a non-enum field would silently write values
            // nothing surfaces or validates against. No seed field combines
            // `extensible: true` with a non-enum type today, but the
            // `extensible` check alone doesn't rule it out, so check
            // explicitly rather than relying on that absence to hold forever.
            if field.field_type != crate::models::SchemaFieldType::Enum {
                return Err(MarkdownError::invalid_params(format!(
                    "Field '{}' on schema '{}' is type '{}', not 'enum' — add_field_values \
                     only applies to enum fields.",
                    addition.field, params.schema_id, field.field_type
                )));
            }

            // Collision check on `.value` (the machine-comparable stored
            // string), across BOTH core_values and existing user_values —
            // never on `.label`, which is display text and may legitimately
            // repeat. Two independently-authored extensions adding
            // the same bare value with different intended semantics must
            // fail loudly rather than silently merge or shadow one another.
            let mut existing_values: std::collections::HashSet<String> = field
                .core_values
                .iter()
                .flatten()
                .chain(field.user_values.iter().flatten())
                .map(|ev| ev.value.clone())
                .collect();

            for new_value in &addition.values {
                if existing_values.contains(&new_value.value) {
                    return Err(MarkdownError::invalid_params(format!(
                        "Value '{}' already exists on field '{}' in schema '{}' — \
                         add_field_values does not overwrite or merge colliding values. \
                         Choose a different value string.",
                        new_value.value, addition.field, params.schema_id
                    )));
                }
                // Track within this same call too, so a caller sending the
                // same value twice in one `values` array (or across two
                // `add_field_values` entries targeting the same field) is
                // rejected rather than silently deduplicated.
                existing_values.insert(new_value.value.clone());
            }

            field
                .user_values
                .get_or_insert_with(Vec::new)
                .extend(addition.values.iter().cloned());
            field_values_added += addition.values.len();
        }
    }

    // Process relationships. `relationships` and `relationships_removed` were
    // already computed above (ahead of field processing, so the extends-
    // parent determination there could see this call's own removals);
    // `add_relationships` is the only part left to fold in here.
    let mut relationships_added = 0;

    if let Some(ref add_rels) = params.add_relationships {
        // Check for duplicates before adding
        for rel in add_rels {
            if relationships.iter().any(|r| r.name == rel.name) {
                return Err(MarkdownError::invalid_params(format!(
                    "Relationship '{}' already exists in schema '{}'",
                    rel.name, params.schema_id
                )));
            }
        }
        // Also reject a relationship this schema would inherit via an
        // already-declared `extends` edge (ADR-078) — the relationship
        // counterpart to the `add_fields` ancestor check above, closing the
        // same gap `resolve_relationships`'s own doc comment describes: no
        // write path previously checked a new relationship's name against
        // the ancestor chain, only against this schema's own current
        // relationships.
        if let Some(ref parent) = current_ancestor_for_additive_check {
            validate_no_relationship_redeclaration(node_service, parent, add_rels).await?;
        }
        let added: Vec<&str> = add_rels.iter().map(|r| r.name.as_str()).collect();
        validate_no_subtype_redeclaration(node_service, &params.schema_id, &[], &added).await?;
        reject_reserved_relationship_names(add_rels)?;
        validate_edge_field_declarations(add_rels)?;
        // Reject a targetType that doesn't exist yet — see
        // validate_relationship_targets. No pending schema here: the
        // schema being edited was loaded above, so a relationship targeting
        // it resolves through the ordinary existence lookup.
        validate_relationship_targets(node_service, add_rels, None).await?;
        reject_reverse_names_declared_as_fields(
            node_service,
            add_rels,
            Some(PendingFields {
                id: params.schema_id.as_str(),
                extends: new_parent_trimmed.as_deref().or(schema.extends.as_deref()),
                fields: fields.as_slice(),
            }),
        )
        .await?;
        relationships_added = add_rels.len();
        relationships.extend(add_rels.clone());
    }

    // `extends` re-target (ADR-078). Absent leaves the current edge alone,
    // matching `title_template`'s posture — there is no way to clear one.
    //
    // Validation is the same as creation's, because the hazards are: a
    // dangling parent, and a cycle. Re-targeting is in fact the *only* way to
    // close a cycle, since at creation time nothing can yet extend the schema
    // being created.
    let mut extends = schema.extends.clone();
    if let Some(ref new_parent) = params.extends {
        let new_parent = new_parent.trim();
        validate_extends_target(node_service, &params.schema_id, new_parent).await?;

        // Redeclaration is checked against the schema's own fields as they
        // stand after this call's add/remove/rename, not as they were loaded —
        // a call that both re-parents and drops the colliding field is legal.
        validate_no_field_redeclaration(node_service, new_parent, &fields).await?;
        // A field the schema already holds is read as a relationship too when
        // the new chain reads that name as one (ADR-112 section 5).
        let own_names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        reject_names_read_as_relationships(
            node_service,
            &params.schema_id,
            &own_names,
            ParentChange {
                old: schema.extends.as_deref(),
                new: Some(new_parent),
                freed: &freed_relationships,
            },
        )
        .await?;
        // Same check for relationships, against the fully-merged
        // relationship list (existing declarations plus this call's own
        // `add_relationships`/`remove_relationships`, already applied
        // above) — mirrors the field check immediately above.
        validate_no_relationship_redeclaration(node_service, new_parent, &relationships).await?;

        // The `extends` edge is itself a declaration, so a new parent counts
        // as one added.
        if extends.as_deref() != Some(new_parent) {
            extends = Some(new_parent.to_string());
            relationships_added += 1;
        }
    }

    // Cross-domain collision within this SAME schema's own final declaration
    // set — `fields`/`relationships` are fully resolved at this point (every
    // add/remove/rename and the extends re-target above already applied), so
    // this catches a name an `add_fields` call and an `add_relationships`
    // call in the SAME request both claim, not just a collision against an
    // ancestor. Runs unconditionally: no extends chain is needed to produce
    // the ambiguity ADR-078 exists to prevent.
    validate_no_same_schema_field_relationship_collision(&fields, &relationships)?;

    // In/out pairing, against the relationship set and extends chain as this
    // call leaves them — after the `extends` re-target above, so a combined
    // call is judged by its result. Only when declarations changed: that is
    // the only way this call can break a pair, here or on a schema mirroring
    // one of this schema's forward declarations. An `extends` re-target is
    // one of those changes — it bumps `relationships_added` above, since the
    // `extends` edge is itself a declaration — which is what brings a
    // re-parent that drops an inherited forward under this check.
    if relationships_added > 0 || relationships_removed > 0 {
        let own_chain =
            match params.extends.as_deref().map(str::trim) {
                Some(new_parent) => {
                    let mut chain = vec![params.schema_id.clone()];
                    chain.extend(node_service.resolve_type_chain(new_parent).await.map_err(
                        |e| {
                            MarkdownError::internal_error(format!(
                                "Failed to resolve extends chain of '{}': {}",
                                new_parent, e
                            ))
                        },
                    )?);
                    chain
                }
                None => node_service
                    .resolve_type_chain(&params.schema_id)
                    .await
                    .map_err(|e| {
                        MarkdownError::internal_error(format!(
                            "Failed to resolve extends chain of '{}': {}",
                            params.schema_id, e
                        ))
                    })?,
            };
        validate_in_declarations_paired(
            node_service,
            &PendingSchema {
                id: &params.schema_id,
                chain: &own_chain,
                relationships: &relationships,
            },
            true,
        )
        .await?;
    }

    // Context paths, checked in Phase 0. A path both removed and added by one
    // call moves to the end of the list.
    let mut context_paths = schema.context_paths.clone();
    let mut context_paths_removed = 0;
    if let Some(remove) = &params.remove_context_paths {
        let before = context_paths.len();
        context_paths.retain(|path| !remove.contains(path));
        context_paths_removed = before - context_paths.len();
    }
    // Phase 0 read the schema before the renames; one already here was added
    // by a call that committed since, and is not stored twice.
    let mut context_paths_added = 0;
    for path in params.add_context_paths.iter().flatten() {
        if !context_paths.contains(path) {
            context_paths.push(path.clone());
            context_paths_added += 1;
        }
    }

    // The schema as this call leaves it. A template, the `abstract` flag and
    // the structural rules keep their current value unless the call sets one.
    // Whether the flag may change was settled in Phase 0
    // (`validate_type_system_changes`).
    let previous_extends = schema.extends.clone();
    let updated_extends = extends.clone();
    let expected_version = schema.envelope.version;
    let (custom_fields, core_fields): (Vec<SchemaField>, Vec<SchemaField>) = fields
        .into_iter()
        .partition(|f| schema.is_core && custom_names.contains(&f.name));
    let updated_schema = SchemaNode {
        is_abstract: params.is_abstract.unwrap_or(schema.is_abstract),
        extends,
        children: params.children.clone().unwrap_or(schema.children),
        parent: params.parent.clone().unwrap_or(schema.parent),
        fields: core_fields,
        custom_fields,
        relationships,
        title_template: params.title_template.clone().or(schema.title_template),
        properties_header_summary_template: params
            .properties_header_summary_template
            .clone()
            .or(schema.properties_header_summary_template),
        context_paths,
        envelope: schema.envelope,
        is_core: schema.is_core,
        schema_version: schema.schema_version,
    };

    // The row's properties (the description is a child subtree and the
    // declarations are relationship-table rows — neither lives in properties).
    let mut properties = schema_node::to_properties(&updated_schema);
    // A core schema ships with context paths, reconciled like any seeded
    // aspect (ADR-072): a call that adds or removes one makes them the
    // user's, so a later shipped change is put to them instead of applied
    // (`NodeService::reconcile_core_context_paths`). Written with the paths.
    // This assigns the whole `_seed` object and relies on the write path
    // merging `_seed` keys, which keeps the aspect's version key; a test in
    // `core_context_paths_seed_test` pins that.
    if updated_schema.is_core && (context_paths_added > 0 || context_paths_removed > 0) {
        properties["_seed"] = serde_json::json!({
            crate::models::SeedAspect::ContextPaths.modified_key(): true,
        });
    }
    let relationships = schema_node::to_declarations(&updated_schema);

    // Validate the updated schema before saving (update_node_unchecked bypasses the behavior
    // pipeline, so we run SchemaNodeBehavior validation explicitly here)
    SchemaNodeBehavior
        .validate_schema_node(&updated_schema)
        .map_err(|e| MarkdownError::invalid_params(format!("Schema validation failed: {}", e)))?;

    // ADR-069 §1b/S3, closing F2's most damaging step: relationship
    // declarations, the fields/templates update, and the description
    // subtree replace land in ONE transaction. Previously up to three
    // independent atomic writes — a failure updating fields after
    // declarations had already changed left a schema read returning an
    // internally inconsistent `SchemaNode` (new relationships,
    // old fields). Any failure in this group now rolls back all of it.
    //
    // Declarations still go first within the group: this is where the
    // live-instance-edge guard runs (removing/retargeting a declaration with
    // edges under it is rejected), and a rejection must leave the schema
    // fully untouched — fields included. That ordering guarantee is now
    // backed by the transaction rather than by hoping nothing fails after it.
    //
    // The identity renames (which rekey node property data) run first inside
    // this same transaction, so a refusal anywhere in the group undoes them.
    //
    // Everything written below was built from the read above, which ran
    // outside this transaction — and `properties` replaces the stored
    // `fields` array wholesale. A rename, relabel or other `update_schema`
    // committing in between would be silently reverted (for a rename,
    // leaving the definition disagreeing with instance data already rekeyed
    // to the new name). So the first thing the transaction does, under the
    // write guard, is confirm the schema node is still at the version Phase
    // 2 read; every writer of a schema definition bumps it. A mismatch
    // rejects the whole group before anything is written.
    let schema_id_for_tx = params.schema_id.clone();
    let relationships_for_tx = relationships.clone();
    let description_for_tx = params.description.clone();
    let added_fields_for_tx = params.add_fields.clone().unwrap_or_default();
    // An `extends` re-target brings every field the new parent chain declares
    // into force on this schema's instances, read from each declaring
    // schema's bucket — grouped by that schema for the instance-value check
    // below. Only when the parent actually changes.
    //
    // Those declarations are read here, outside the transaction, so the
    // version of every schema on the new parent chain is recorded alongside
    // and re-checked under the write guard: a type change on one of them
    // committing in between would otherwise let this call judge instance
    // values against a declaration that no longer stands.
    let mut inherited_by_owner: Vec<(String, Vec<SchemaField>)> = Vec::new();
    let mut parent_chain_versions: Vec<(String, i64)> = Vec::new();
    if let Some(new_parent) = params.extends.as_deref().map(str::trim) {
        if previous_extends.as_deref() != Some(new_parent) {
            let (parent_fields, owners, parent_chain) = node_service
                .resolve_field_owners(new_parent)
                .await
                .map_err(|e| {
                    MarkdownError::internal_error(format!(
                        "Failed to resolve fields of '{}': {}",
                        new_parent, e
                    ))
                })?;
            for ancestor in parent_chain {
                let version = node_service
                    .get_node(&ancestor)
                    .await
                    .map_err(|e| {
                        MarkdownError::internal_error(format!(
                            "Failed to read schema '{}': {}",
                            ancestor, e
                        ))
                    })?
                    .map(|n| n.version)
                    .unwrap_or_default();
                parent_chain_versions.push((ancestor, version));
            }
            for field in parent_fields {
                // `resolve_field_owners` records an owner for every field it
                // returns; the fallback only keeps this total.
                let owner = owners
                    .get(&field.name)
                    .cloned()
                    .unwrap_or_else(|| new_parent.to_string());
                match inherited_by_owner.iter_mut().find(|(o, _)| *o == owner) {
                    Some((_, fields)) => fields.push(field),
                    None => inherited_by_owner.push((owner, vec![field])),
                }
            }
        }
    }
    let node_service_for_tx = Arc::clone(node_service);
    let committed = node_service
        .with_transaction(move |tx| {
            let node_service = Arc::clone(&node_service_for_tx);
            let schema_id = schema_id_for_tx.clone();
            let relationships = relationships_for_tx.clone();
            let description = description_for_tx.clone();
            let properties = properties.clone();
            let added_fields = added_fields_for_tx.clone();
            let inherited_by_owner = inherited_by_owner.clone();
            let parent_chain_versions = parent_chain_versions.clone();
            let schema_as_stored = schema_as_stored.clone();
            let identity_renames = identity_renames.clone();
            Box::pin(async move {
                let current = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), &schema_id)
                    .await
                    .map_err(NodeServiceError::from_store)?
                    .ok_or_else(|| NodeServiceError::node_not_found(&schema_id))?;
                if current.version != expected_version {
                    return Err(NodeServiceError::VersionConflict {
                        node_id: schema_id.clone(),
                        expected_version,
                        actual_version: current.version,
                    });
                }
                for (ancestor, expected_version) in &parent_chain_versions {
                    let actual_version =
                        crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), ancestor)
                            .await
                            .map_err(NodeServiceError::from_store)?
                            .map(|n| n.version)
                            .unwrap_or_default();
                    if actual_version != *expected_version {
                        return Err(NodeServiceError::VersionConflict {
                            node_id: ancestor.clone(),
                            expected_version: *expected_version,
                            actual_version,
                        });
                    }
                }

                // Identity renames: migrate each type's stored property data
                // inside this transaction, so any later refusal rolls the
                // migration back with the rest of the group.
                let mut working = schema_as_stored.clone();
                for (from, to) in &identity_renames {
                    node_service
                        .rename_schema_field_step_in_tx(tx, &mut working, from, to)
                        .await?;
                }

                // Values stored under an added field's name must satisfy its
                // new declaration. `remove_fields` drops a declaration but
                // leaves instance values in place, so re-adding the name with
                // another type (or an enum without a stored value) would
                // otherwise leave those nodes failing validation on every
                // later write. Checked under the write guard, against the
                // state this write commits over.
                NodeService::reject_incompatible_instance_values(
                    tx,
                    &schema_id,
                    &schema_id,
                    &added_fields,
                )
                .await?;

                if relationships_added > 0 || relationships_removed > 0 {
                    node_service
                        .set_schema_relationships_in_tx(tx, &schema_id, &relationships)
                        .await?;
                }

                // The same check for a re-target's newly inherited fields,
                // after the new edge is written so each instance's chain
                // resolves through it. A bucket left from an earlier parent,
                // or from a retype, comes back into scope here unchanged.
                for (owner, fields) in &inherited_by_owner {
                    NodeService::reject_incompatible_instance_values(tx, &schema_id, owner, fields)
                        .await?;
                }

                // The definition is written whole. An optional key it no
                // longer carries (a rule back at `any`, a type no longer
                // abstract) is sent as `null`, which removes the stored one.
                let mut properties = properties;
                for key in NodeService::OPTIONAL_SCHEMA_DEFINITION_KEYS {
                    if properties.get(key).is_none() {
                        properties[key] = serde_json::Value::Null;
                    }
                }
                let update = NodeUpdate {
                    properties: Some(properties),
                    ..Default::default()
                };
                node_service
                    .update_node_unchecked_in_tx(tx, &schema_id, update)
                    .await?;

                if let Some(ref new_description) = description {
                    crate::db::SqliteStore::delete_children_subtree_unchecked_in_tx(
                        tx.store_tx(),
                        &schema_id,
                    )
                    .await
                    .map_err(|e| {
                        NodeServiceError::transaction_failed(format!(
                            "Failed to delete description subtree for schema '{schema_id}': {e}"
                        ))
                    })?;
                    create_description_subtree_in_tx(
                        &node_service,
                        tx,
                        &schema_id,
                        new_description,
                    )
                    .await
                    .map_err(|e| {
                        // Preserve InvalidParams as InvalidUpdate rather than
                        // flattening to transaction_failed: the outer match
                        // below discriminates InvalidUpdate -> invalid_params
                        // (a client mistake) from everything else ->
                        // internal_error, and TransactionFailed is reserved
                        // for the commit/rollback machinery itself breaking
                        // (ADR-069 §2a), not a validation failure surfaced
                        // through a different error type at this boundary.
                        match e {
                            MarkdownError::InvalidParams(msg) => {
                                NodeServiceError::invalid_update(msg)
                            }
                            other => NodeServiceError::transaction_failed(other.to_string()),
                        }
                    })?;
                }

                Ok(())
            })
        })
        .await;

    // The schema's embedding is built from its name, fields and description,
    // so a change to any of them leaves it stale.
    // A rejected call queues nothing: a stale embedding is out of the index
    // until it is rebuilt. A committed call queues whatever it changed, a
    // relationship-only change included, though relationships are not part
    // of the embedded text. The transaction runs in a caller-held
    // boundary, which queues nothing itself (ADR-069 §5).
    #[cfg(feature = "nlp")]
    if committed.is_ok() {
        node_service
            .queue_root_for_embedding(&params.schema_id)
            .await;
    }

    committed.map_err(|e| match e {
        NodeServiceError::InvalidUpdate(_) => MarkdownError::invalid_params(e.to_string()),
        NodeServiceError::VersionConflict { ref node_id, .. } => {
            let changed = if *node_id == params.schema_id {
                format!("Schema '{}' changed concurrently", node_id)
            } else {
                format!(
                    "Schema '{}', on the new extends chain of '{}', changed concurrently",
                    node_id, params.schema_id
                )
            };
            MarkdownError::invalid_params(format!(
                "{} while this update was being applied; none of its field, relationship, \
                     rename or description changes were written. Re-read the schema and retry.",
                changed
            ))
        }
        other => MarkdownError::internal_error(format!("Failed to update schema: {}", other)),
    })?;

    // Taking a relationship away can leave a context path, on this schema or
    // on any other, naming something that no longer resolves; a context read
    // of that type then fails until the path is removed. The author is told
    // here, where the change was made.
    let stranded_context_paths = if relationships_removed > 0 || previous_extends != updated_extends
    {
        // The update is committed: a failure to look must not report it as
        // failed.
        stranded_context_paths(node_service)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(
                    schema_id = %params.schema_id,
                    error = %e,
                    "Could not check for stranded context paths after a schema update"
                );
                Vec::new()
            })
    } else {
        Vec::new()
    };

    Ok(SchemaUpdateOutput {
        schema_id: params.schema_id,
        success: true,
        fields_added: if fields_added > 0 {
            Some(fields_added)
        } else {
            None
        },
        fields_removed: if fields_removed > 0 {
            Some(fields_removed)
        } else {
            None
        },
        fields_renamed: if fields_renamed > 0 {
            Some(fields_renamed)
        } else {
            None
        },
        field_values_added: if field_values_added > 0 {
            Some(field_values_added)
        } else {
            None
        },
        relationships_added: if relationships_added > 0 {
            Some(relationships_added)
        } else {
            None
        },
        relationships_removed: if relationships_removed > 0 {
            Some(relationships_removed)
        } else {
            None
        },
        context_paths_added: (context_paths_added > 0).then_some(context_paths_added),
        context_paths_removed: (context_paths_removed > 0).then_some(context_paths_removed),
        stranded_context_paths: (!stranded_context_paths.is_empty())
            .then_some(stranded_context_paths),
        affected_plays: affected_names,
    })
}

// ============================================================================
// Description Subtree Helpers
// ============================================================================

/// Create a description child subtree under a schema node.
///
/// Parses the markdown description into node types (text, header, etc.) and
/// inserts them as children of the schema node via bulk insert. The subtree
/// is then included in the schema's embedding via `get_aggregated_content`,
/// enabling synonym-based semantic discovery of schemas.
///
/// `_in_tx`-only (ADR-069 §1b/S3): both callers (`handle_create_schema`,
/// `handle_update_schema`) compose this into an outer transaction via
/// `NodeService::bulk_create_hierarchy_in_tx` — there is deliberately no
/// standalone non-`_in_tx` version, since nothing calls this outside a
/// transaction.
async fn create_description_subtree_in_tx(
    node_service: &Arc<NodeService>,
    tx: &crate::services::node_service::NodeServiceTx<'_>,
    schema_id: &str,
    description: &str,
) -> Result<(), MarkdownError> {
    use crate::markdown::prepare_nodes_from_markdown;

    if description.trim().is_empty() {
        return Ok(());
    }

    let prepared = prepare_nodes_from_markdown(description, Some(schema_id.to_string()))?;
    if prepared.is_empty() {
        return Ok(());
    }

    let bulk_nodes: Vec<(
        String,
        String,
        String,
        Option<String>,
        f64,
        serde_json::Value,
    )> = prepared
        .into_iter()
        .map(|n| {
            (
                n.id,
                n.node_type,
                n.content,
                n.parent_id,
                n.order,
                n.properties,
            )
        })
        .collect();

    node_service
        .bulk_create_hierarchy_in_tx(tx, bulk_nodes)
        .await
        .map_err(|e| {
            // Preserve the client-mistake/server-fault distinction rather
            // than flattening everything to `internal_error`: a genuinely
            // invalid description (e.g. content failing behavior or schema
            // field validation) is a client mistake, not a server fault,
            // and callers one layer up (`handle_update_schema`) discriminate
            // on this to decide invalid_params vs. internal_error.
            // `prepare_bulk_hierarchy_nodes` can surface either variant
            // depending on which validator rejects first (behaviors ->
            // ValidationFailed, schema field checks -> InvalidUpdate).
            match e {
                NodeServiceError::InvalidUpdate(msg) => MarkdownError::invalid_params(format!(
                    "Failed to create description subtree for schema '{schema_id}': {msg}"
                )),
                NodeServiceError::ValidationFailed(msg) => MarkdownError::invalid_params(format!(
                    "Failed to create description subtree for schema '{schema_id}': {msg}"
                )),
                other => MarkdownError::internal_error(format!(
                    "Failed to create description subtree for schema '{}': {}",
                    schema_id, other
                )),
            }
        })?;

    Ok(())
}

#[cfg(test)]
#[path = "schema_test.rs"]
mod schema_test;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::schema::SchemaProtectionLevel;

    #[test]
    fn test_normalize_schema_id() {
        use crate::services::node_service::normalize_schema_id;
        assert_eq!(normalize_schema_id("Invoice"), "invoice");
        assert_eq!(normalize_schema_id("Customer Profile"), "customer-profile");
        assert_eq!(normalize_schema_id("code_block"), "code-block");
        assert_eq!(normalize_schema_id("Project"), "project");
    }

    #[test]
    fn test_integration_schema_id_generation() {
        use crate::services::node_service::normalize_schema_id;
        let entity_name = "Customer Invoice";
        let schema_id = normalize_schema_id(entity_name);
        assert_eq!(schema_id, "customer-invoice");
    }

    fn field(name: &str) -> SchemaField {
        SchemaField {
            name: name.to_string(),
            friendly_name: name.to_string(),
            field_type: crate::models::SchemaFieldType::Text,
            local_only: false,
            protection: SchemaProtectionLevel::User,
            core_values: None,
            user_values: None,
            indexed: false,
            required: None,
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

    #[test]
    fn test_warn_reserved_property_names_warns_on_collision() {
        let (fields, warnings) =
            warn_reserved_property_names(vec![field("status"), field("capacity")]);

        // Explicit fields are stored verbatim — never silently rewritten.
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "status");
        assert_eq!(fields[1].name, "capacity");

        assert!(
            warnings
                .iter()
                .any(|w| w.contains("status") && w.contains("reserved core property")),
            "Expected a reserved-core-property warning for 'status', got {warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("capacity")),
            "Unreserved field name should not warn, got {warnings:?}"
        );
    }

    #[test]
    fn test_warn_reserved_property_names_no_collision_no_warnings() {
        let (fields, warnings) = warn_reserved_property_names(vec![field("email")]);
        assert_eq!(fields.len(), 1);
        assert!(warnings.is_empty());
    }

    // --- validate_edge_field_declarations ------------------------------------

    use crate::models::schema::{
        EdgeField, EnumValue, RelationshipCardinality, RelationshipDirection, SchemaRelationship,
    };

    /// A relationship carrying exactly the given edge fields.
    fn rel_with_edge_fields(edge_fields: Vec<EdgeField>) -> SchemaRelationship {
        SchemaRelationship {
            name: "member_of_org".to_string(),
            target_type: Some("collection".to_string()),
            direction: RelationshipDirection::Out,
            cardinality: RelationshipCardinality::Many,
            required: None,
            reverse_name: "orgs".to_string(),
            reverse_cardinality: RelationshipCardinality::Many,
            edge_fields: Some(edge_fields),
            description: None,
        }
    }

    fn edge_field(name: &str, field_type: &str) -> EdgeField {
        EdgeField {
            name: name.to_string(),
            field_type: field_type.parse().unwrap(),
            core_values: None,
            indexed: None,
            required: None,
            default: None,
            target_type: None,
            description: None,
        }
    }

    fn rbac_values() -> Vec<EnumValue> {
        vec![
            EnumValue::new("owner".to_string(), "Owner".to_string()),
            EnumValue::new("editor".to_string(), "Editor".to_string()),
            EnumValue::new("viewer".to_string(), "Viewer".to_string()),
        ]
    }

    #[test]
    fn edge_enum_with_values_and_valid_default_is_accepted() {
        // The motivating RBAC shape from the issue.
        let mut role = edge_field("role", "enum");
        role.core_values = Some(rbac_values());
        role.required = Some(true);
        role.default = Some(serde_json::json!("viewer"));

        let rels = vec![rel_with_edge_fields(vec![role])];
        assert!(validate_edge_field_declarations(&rels).is_ok());
    }

    #[test]
    fn a_link_edge_field_is_rejected() {
        let rel = rel_with_edge_fields(vec![edge_field("source", "link")]);
        let message = validate_edge_field_declarations(&[rel])
            .unwrap_err()
            .to_string();
        assert!(message.contains("node field type only"), "{message}");
    }

    #[test]
    fn edge_enum_without_core_values_is_rejected() {
        let rels = vec![rel_with_edge_fields(vec![edge_field("role", "enum")])];
        let err = validate_edge_field_declarations(&rels).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("role") && msg.contains("coreValues"),
            "expected an error naming the field and coreValues, got: {msg}"
        );
    }

    #[test]
    fn edge_enum_with_empty_core_values_is_rejected() {
        let mut role = edge_field("role", "enum");
        role.core_values = Some(vec![]);
        let rels = vec![rel_with_edge_fields(vec![role])];
        assert!(validate_edge_field_declarations(&rels).is_err());
    }

    #[test]
    fn core_values_on_a_non_enum_edge_field_is_rejected() {
        // A value set on a field nothing validates against is a declaration
        // whose author believed it would be enforced.
        let mut role = edge_field("role", "text");
        role.core_values = Some(rbac_values());
        let rels = vec![rel_with_edge_fields(vec![role])];
        let err = validate_edge_field_declarations(&rels).unwrap_err();
        assert!(
            err.to_string().contains("only meaningful on an enum"),
            "got: {err}"
        );
    }

    #[test]
    fn edge_enum_default_outside_the_declared_set_is_rejected() {
        let mut role = edge_field("role", "enum");
        role.core_values = Some(rbac_values());
        role.default = Some(serde_json::json!("admin"));

        let rels = vec![rel_with_edge_fields(vec![role])];
        let err = validate_edge_field_declarations(&rels).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("admin") && msg.contains("owner"),
            "error should name the bad default and the legal values, got: {msg}"
        );
    }

    #[test]
    fn edge_enum_non_string_default_is_rejected() {
        let mut role = edge_field("role", "enum");
        role.core_values = Some(rbac_values());
        role.default = Some(serde_json::json!(3));

        let rels = vec![rel_with_edge_fields(vec![role])];
        assert!(validate_edge_field_declarations(&rels).is_err());
    }

    #[test]
    fn edge_enum_duplicate_values_are_rejected() {
        let mut role = edge_field("role", "enum");
        let mut values = rbac_values();
        values.push(EnumValue::new(
            "owner".to_string(),
            "Owner (duplicate)".to_string(),
        ));
        role.core_values = Some(values);

        let rels = vec![rel_with_edge_fields(vec![role])];
        let err = validate_edge_field_declarations(&rels).unwrap_err();
        assert!(err.to_string().contains("more than once"), "got: {err}");
    }

    #[test]
    fn non_enum_edge_fields_and_relationships_without_edge_fields_are_untouched() {
        let plain = vec![
            rel_with_edge_fields(vec![
                edge_field("billing_date", "date"),
                edge_field("payment_terms", "text"),
            ]),
            SchemaRelationship {
                edge_fields: None,
                ..rel_with_edge_fields(vec![])
            },
        ];
        assert!(validate_edge_field_declarations(&plain).is_ok());
    }
}
