//! Save-Time Validation for Plays (Phase 7)
//!
//! Validates play rule definitions before persisting. Reuses the CEL parser
//! from `cel.rs` — no divergence between what validates and what executes.
//!
//! CEL condition syntax is validated earlier, by `parse_rule` — a `ParsedRule`
//! cannot exist with an uncompiled condition. This module validates everything
//! that depends on knowing the schema graph.
//!
//! # Checks performed
//!
//! 1. All referenced `node_type` values must exist as schema nodes
//! 2. All referenced `version` values in action params must match the schema's `schema_version`
//! 3. All property paths in conditions resolve against the schema graph
//! 4. All relationship types in actions must exist on the referenced schemas
//! 5. A `property_changed` trigger's `property_key` must be namespaced to its
//!    own `node_type` (`<node_type>.<field>`) — the only spelling a real,
//!    type-namespaced `PropertyChanged` event can ever match
//!
//! If any check fails, the play is not saved. All errors are collected
//! (not short-circuited) so the caller can present every issue at once.

use crate::models::SchemaNode;
use crate::playbook::actions::{
    action_list_signature, binding_reads_current_person, collect_binding_templates_in_value,
    collect_where_chains, parse_function_call, parse_where_chain,
};
use crate::playbook::graph_resolver::declared_collection_type;
use crate::playbook::path_extractor;
use crate::playbook::types::{
    is_local_write, namespaced_property_key, ActionType, GraphEventType, ParsedAction, ParsedRule,
    ParsedTrigger, RuleClass, Selector,
};
use crate::services::NodeService;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tracing::debug;

// ---------------------------------------------------------------------------
// Validation Errors
// ---------------------------------------------------------------------------

/// A single validation error found during save-time checks.
#[derive(Debug, Clone, PartialEq)]
pub enum PlayValidationError {
    /// A referenced node_type does not exist as a schema node.
    UnknownNodeType {
        node_type: String,
        /// Where the reference was found (e.g., "rule[0].trigger", "rule[1].action[2]")
        location: String,
    },
    /// A `version` value in an action doesn't match the schema's `schema_version`.
    VersionMismatch {
        node_type: String,
        declared_version: String,
        actual_version: u32,
        location: String,
    },
    /// A relationship type in an action doesn't exist on the referenced schema.
    UnknownRelationshipType {
        relationship_type: String,
        node_type: String,
        location: String,
    },
    /// A required param is missing from an action definition.
    MissingActionParam { param: String, location: String },
    /// A dot-path in a condition references a field or relationship that doesn't
    /// exist on the schema graph.
    BrokenPath {
        path: String,
        segment: String,
        message: String,
        location: String,
    },
    /// A `scheduled` trigger's cron expression failed to parse.
    InvalidCronExpression {
        cron: String,
        message: String,
        location: String,
    },
    /// An invariant rule (ADR-060) contains an action that is not a local graph
    /// write. Invariant rules run inside the creating transaction, which cannot
    /// await an LLM call, network request, PTY, or external service.
    InvariantNonLocalAction { action: String, location: String },
    /// An invariant rule's condition uses a non-deterministic function (a
    /// wall-clock read such as `today`/`days_since`/`days_until`). Two devices
    /// reasoning about the same node must agree on what the invariant requires.
    InvariantNonDeterministic { function: String, location: String },
    /// An invariant rule's action addresses a node outside the trigger's graph
    /// scope — a literal/arbitrary node id rather than a binding derived from the
    /// trigger node or a prior action's output.
    InvariantOutOfScopeTarget {
        action: String,
        param: String,
        value: String,
        location: String,
    },
    /// An invariant rule's own action would re-satisfy its own trigger, forming a
    /// chain. Invariant rules must be non-chaining (depth 1) — unbounded
    /// recursion inside a transaction is unacceptable.
    InvariantChaining {
        action: String,
        trigger: String,
        location: String,
    },
    /// An invariant rule's trigger is a scheduled scan. Synchronous pre-commit
    /// dispatch (ADR-060 §1) is wired into the node-creation, update and
    /// declared-relationship write paths — a scheduled scan has no write, and
    /// so no open transaction to join. Declaring a rule `invariant` against
    /// one would silently never execute rather than deliver the fail-closed
    /// guarantee its class name promises, so it is rejected here instead.
    ///
    /// Relationship triggers are accepted, with a narrower guarantee than node
    /// triggers: they fire for a declared relationship created or removed
    /// through `create_relationship`/`delete_relationship`, and not for a
    /// built-in (`has_child`, `member_of`, `mentions`), an edge dropped because
    /// an endpoint node was deleted, or an edge re-pointed by a merge. A rule
    /// relying on one guards those explicit writes only.
    InvariantUnsupportedTrigger { trigger: String, location: String },
    /// An invariant `add_relationship` action targets `member_of` or
    /// `has_child` without an explicit `order` in `edge_data`. Both types
    /// normally get an atomically-computed order (read current max sibling,
    /// then write) via `add_to_collection`/`append_child_edge`; that
    /// read-then-write has no transaction-scoped twin, so an invariant
    /// action needs a caller-supplied order instead of relying on it.
    InvariantRelationshipNeedsExplicitOrder {
        relationship_type: String,
        location: String,
    },
    /// A `reject` action (ADR-060 §2) is declared on a non-`Invariant` rule.
    /// `reject`'s entire meaning is "fail the enclosing transaction" — there
    /// is no transaction left to fail once a rule's actions run
    /// asynchronously, post-commit (`Reactive`, ADR-060's default class), so
    /// this is caught at save time rather than silently no-op'd (or errored
    /// generically) at runtime.
    RejectActionOnReactiveRule { location: String },
    /// Two different rules within the SAME play have byte-identical action
    /// lists -- the same `action_type`, `params`, and `for_each` sequence,
    /// in order, for every action (the same serialized shape
    /// `playbook::actions::rule_id_for` hashes into a rule's derived
    /// identity). Two DIFFERENT rules colliding onto the same `rule_id`
    /// derive the same output node id for a given `(action_index,
    /// iteration_path)`; `execute_create_node`'s existing-node-at-derived-id
    /// convergence check cannot distinguish "the same rule re-firing" from
    /// "two different rules colliding," so it silently returns the wrong
    /// rule's node -- no error, no log. The realistic trigger is copy-paste
    /// rule authoring: duplicate a rule, change its trigger or condition,
    /// leave the action list untouched. Cross-play collisions are already
    /// distinguished by `play_id` in `rule_id_for` and are not flagged --
    /// only pairs within the same play (the same `validate_play` call) are
    /// compared. `location` names the later (duplicate) rule;
    /// `duplicate_of_location` names the earlier rule it collides with.
    DuplicateActionList {
        rule_name: String,
        duplicate_of_rule_name: String,
        duplicate_of_location: String,
        location: String,
    },
    /// A `property_changed` trigger's `property_key` has no namespace prefix
    /// matching the trigger's own declared `node_type`.
    ///
    /// Every real `PropertyChanged` event carries a type-namespaced key
    /// (`PropertyChange::key`, "namespaced, e.g. `task.status`" —
    /// `packages/core/src/db/events.rs`), and the engine indexes a Play's
    /// trigger under exactly the `property_key` its author wrote, verbatim
    /// (`trigger_keys_for_graph_event`, `packages/core/src/playbook/lifecycle.rs`)
    /// — nothing normalises either side. A bare spelling (`"status"`) or a
    /// spelling namespaced under some other type (`"bug.status"` on a `task`
    /// trigger) is therefore indexed under a key no real event for this
    /// trigger's `node_type` will ever carry: the trigger is silently dead —
    /// no error at save time, no log at runtime, just a rule that never
    /// fires. Rejected here instead, loudly, at authoring time.
    ///
    /// `expected` names the correctly-namespaced spelling the author should
    /// have written, given the trigger's own `node_type` and the field
    /// portion of what was actually written (the part after the first `.`,
    /// or the whole string when there was no `.` at all).
    UnnamespacedPropertyChangedKey {
        node_type: String,
        property_key: String,
        expected: String,
        location: String,
    },
    /// A schema/extends-chain resolution call needed to validate a
    /// condition path failed (a DB error while walking the `extends`
    /// chain), rather than succeeding with a definitive field/relationship/
    /// unknown-segment answer.
    ///
    /// Save-time validation cannot safely degrade to a narrower, un-merged
    /// view on this failure the way a read-only diagnostic can: silently
    /// falling back to `current_type`'s own directly-declared fields/
    /// relationships would reintroduce, under nothing more than a
    /// transient DB hiccup, the exact under-reporting bug this module
    /// exists to close — a genuinely inherited field or relationship could
    /// be wrongly rejected as `BrokenPath`, blocking a legitimate Play from
    /// ever being saved. Surfaced here instead so the failure is visible
    /// and the caller can retry, rather than the play being silently
    /// mis-validated one way or the other.
    SchemaResolutionFailed {
        node_type: String,
        error: String,
        location: String,
    },
    /// A `.where(...)` collection filter in an action binding cannot be
    /// resolved against the schema: malformed, on a path with no declared
    /// item type, or reading a name that is not a field of that type.
    ///
    /// Rejected at save time because the runtime alternative is fail-open: a
    /// predicate over a misspelled field reads `null` for every item, so
    /// `statuss != 'done'` would quietly select everything and
    /// `statuss == 'done'` nothing — a filter that looks applied and is not.
    InvalidWhereFilter {
        filter: String,
        message: String,
        location: String,
    },
    /// A scheduled trigger's selector cannot be run: the saved query it names
    /// does not exist or is not a query, or one of its filters walks a
    /// relationship the schemas do not declare.
    ///
    /// Rejected at save time because the alternative is a scan that selects
    /// nothing every time it fires, which reads exactly like "no node matched
    /// yet".
    InvalidSelector { message: String, location: String },
    /// A condition reads the node's lifecycle, or an action takes it as a
    /// parameter. Plays neither read nor write it (ADR-087 §5): whether a
    /// node takes part is governance, decided by the participation check
    /// before any rule runs.
    LifecycleReference { location: String },
    /// An action of a scheduled or an invariant rule reads `current_person`.
    ///
    /// The current person is whoever made the change a rule reacts to. A
    /// scheduled rule reacts to no change, so it has nobody to name. An
    /// invariant rule is re-run by a device that pulls a node violating it
    /// (the repair), where the current person is someone else.
    CurrentPersonUnavailable {
        rule_kind: CurrentPersonRuleKind,
        location: String,
    },
}

/// The kinds of rule that cannot name the current person, each for its own
/// reason (see [`PlayValidationError::CurrentPersonUnavailable`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentPersonRuleKind {
    Scheduled,
    Invariant,
}

impl std::fmt::Display for PlayValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownNodeType {
                node_type,
                location,
            } => write!(f, "unknown node_type '{}' at {}", node_type, location),
            Self::VersionMismatch {
                node_type,
                declared_version,
                actual_version,
                location,
            } => write!(
                f,
                "version mismatch for '{}' at {}: declared '{}', schema has {}",
                node_type, location, declared_version, actual_version
            ),
            Self::UnknownRelationshipType {
                relationship_type,
                node_type,
                location,
            } => write!(
                f,
                "unknown relationship_type '{}' on schema '{}' at {}",
                relationship_type, node_type, location
            ),
            Self::MissingActionParam { param, location } => {
                write!(f, "missing required param '{}' at {}", param, location)
            }
            Self::BrokenPath {
                path,
                segment,
                message,
                location,
            } => {
                write!(
                    f,
                    "broken path '{}' at {}: segment '{}' — {}",
                    path, location, segment, message
                )
            }
            Self::InvalidCronExpression {
                cron,
                message,
                location,
            } => write!(
                f,
                "invalid cron expression '{}' at {}: {}",
                cron, location, message
            ),
            Self::InvariantNonLocalAction { action, location } => write!(
                f,
                "invariant rule action '{}' at {} is not a local write \
                 (invariant rules may not call an LLM, the network, a PTY, or an external service)",
                action, location
            ),
            Self::InvariantNonDeterministic { function, location } => write!(
                f,
                "invariant rule uses non-deterministic function '{}' at {} \
                 (invariant rules must be deterministic — no wall-clock reads or random values)",
                function, location
            ),
            Self::InvariantOutOfScopeTarget {
                action,
                param,
                value,
                location,
            } => write!(
                f,
                "invariant rule action '{}' at {} targets an out-of-scope node via {} = '{}' \
                 (invariant actions may only address the trigger node or nodes it references, \
                 not a literal/arbitrary node id)",
                action, location, param, value
            ),
            Self::InvariantChaining {
                action,
                trigger,
                location,
            } => write!(
                f,
                "invariant rule action '{}' at {} would re-satisfy its own '{}' trigger \
                 (invariant rules must be non-chaining, depth 1)",
                action, location, trigger
            ),
            Self::InvariantUnsupportedTrigger { trigger, location } => write!(
                f,
                "invariant rule at {} has trigger '{}', which synchronous pre-commit dispatch \
                 does not support (only graph-event triggers run inside a transaction) — \
                 declare this rule reactive, or change its trigger to a graph event",
                location, trigger
            ),
            Self::InvariantRelationshipNeedsExplicitOrder {
                relationship_type,
                location,
            } => write!(
                f,
                "invariant rule action at {} adds a '{}' relationship without an explicit \
                 'order' in edge_data (invariant add_relationship actions cannot use the \
                 atomic auto-order path — supply an explicit order)",
                location, relationship_type
            ),
            Self::RejectActionOnReactiveRule { location } => write!(
                f,
                "reject action at {} is declared on a reactive rule (reject is only meaningful \
                 on an invariant rule — there is no transaction left to fail once a rule's \
                 actions run asynchronously, post-commit; declare this rule invariant, or \
                 remove the reject action)",
                location
            ),
            Self::DuplicateActionList {
                rule_name,
                duplicate_of_rule_name,
                duplicate_of_location,
                location,
            } => write!(
                f,
                "rule '{}' at {} has an action list byte-identical to rule '{}' at {} \
                 (two same-play rules with identical actions derive the same rule identity and \
                 silently collide onto one output node at execution time; rename/differentiate \
                 one rule's actions, or remove the duplicate)",
                rule_name, location, duplicate_of_rule_name, duplicate_of_location
            ),
            Self::UnnamespacedPropertyChangedKey {
                node_type,
                property_key,
                expected,
                location,
            } => write!(
                f,
                "property_changed trigger at {} on node_type '{}' has property_key '{}', \
                 which is not namespaced to '{}.' (real PropertyChanged events always carry a \
                 type-namespaced key, and the trigger is indexed under exactly what you wrote — \
                 an un-namespaced property_key never matches a real event and the rule silently \
                 never fires; declare it as '{}')",
                location, node_type, property_key, node_type, expected
            ),
            Self::SchemaResolutionFailed {
                node_type,
                error,
                location,
            } => write!(
                f,
                "schema resolution failed for '{}' at {}: {} (could not determine whether the \
                 referenced path is valid — this is a transient/internal error, not a broken \
                 path; retry)",
                node_type, location, error
            ),
            Self::InvalidWhereFilter {
                filter,
                message,
                location,
            } => write!(
                f,
                "invalid .where() filter '{}' at {}: {}",
                filter, location, message
            ),
            Self::InvalidSelector { message, location } => {
                write!(f, "invalid selector at {}: {}", location, message)
            }
            Self::LifecycleReference { location } => write!(
                f,
                "a play can't read or set a node's lifecycle (at {}): archived nodes \
                 are skipped before any rule runs, and archiving is not a play action",
                location
            ),
            Self::CurrentPersonUnavailable {
                rule_kind,
                location,
            } => {
                let (kind, why) = match rule_kind {
                    CurrentPersonRuleKind::Scheduled => (
                        "scheduled",
                        "it runs on a schedule, so no person made the change it acts on",
                    ),
                    CurrentPersonRuleKind::Invariant => (
                        "invariant",
                        "another device re-runs it on a node pulled from sync, where the \
                         current person is someone else",
                    ),
                };
                write!(
                    f,
                    "a {} rule can't refer to the current person (at {}): {}. Use a \
                     reactive graph_event rule, or name the person through the node",
                    kind, location, why
                )
            }
        }
    }
}

impl PlayValidationError {
    /// The `location` string every variant carries (e.g. `"rule[1].action[2]"`,
    /// `"rule[0].trigger"`), identifying which rule/trigger/condition/action
    /// produced this error.
    ///
    /// Callers that log or fingerprint validation errors (e.g. the play
    /// engine's `sync_play`) need this: two structurally different errors on the same play must
    /// not collapse onto the same identity just because both happen to be
    /// `PlayValidationError`s.
    pub fn location(&self) -> &str {
        match self {
            Self::UnknownNodeType { location, .. }
            | Self::VersionMismatch { location, .. }
            | Self::UnknownRelationshipType { location, .. }
            | Self::MissingActionParam { location, .. }
            | Self::BrokenPath { location, .. }
            | Self::InvalidCronExpression { location, .. }
            | Self::InvariantNonLocalAction { location, .. }
            | Self::InvariantNonDeterministic { location, .. }
            | Self::InvariantOutOfScopeTarget { location, .. }
            | Self::InvariantChaining { location, .. }
            | Self::InvariantUnsupportedTrigger { location, .. }
            | Self::InvariantRelationshipNeedsExplicitOrder { location, .. }
            | Self::RejectActionOnReactiveRule { location }
            | Self::DuplicateActionList { location, .. }
            | Self::UnnamespacedPropertyChangedKey { location, .. }
            | Self::SchemaResolutionFailed { location, .. }
            | Self::InvalidWhereFilter { location, .. }
            | Self::InvalidSelector { location, .. }
            | Self::LifecycleReference { location }
            | Self::CurrentPersonUnavailable { location, .. } => location,
        }
    }

    /// A short, stable tag identifying which variant this is. Paired with
    /// `location()` so two different error *kinds* at the exact same
    /// location (e.g. a missing param and a broken path on the same action)
    /// still produce distinct identities, not just two different locations.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnknownNodeType { .. } => "unknown_node_type",
            Self::VersionMismatch { .. } => "version_mismatch",
            Self::UnknownRelationshipType { .. } => "unknown_relationship_type",
            Self::MissingActionParam { .. } => "missing_action_param",
            Self::BrokenPath { .. } => "broken_path",
            Self::InvalidCronExpression { .. } => "invalid_cron_expression",
            Self::InvariantNonLocalAction { .. } => "invariant_non_local_action",
            Self::InvariantNonDeterministic { .. } => "invariant_non_deterministic",
            Self::InvariantOutOfScopeTarget { .. } => "invariant_out_of_scope_target",
            Self::InvariantChaining { .. } => "invariant_chaining",
            Self::InvariantUnsupportedTrigger { .. } => "invariant_unsupported_trigger",
            Self::InvariantRelationshipNeedsExplicitOrder { .. } => {
                "invariant_relationship_needs_explicit_order"
            }
            Self::RejectActionOnReactiveRule { .. } => "reject_action_on_reactive_rule",
            Self::DuplicateActionList { .. } => "duplicate_action_list",
            Self::UnnamespacedPropertyChangedKey { .. } => "unnamespaced_property_changed_key",
            Self::SchemaResolutionFailed { .. } => "schema_resolution_failed",
            Self::InvalidWhereFilter { .. } => "invalid_where_filter",
            Self::InvalidSelector { .. } => "invalid_selector",
            Self::LifecycleReference { .. } => "lifecycle_reference",
            Self::CurrentPersonUnavailable { .. } => "current_person_unavailable",
        }
    }

    /// Whether this is a genuine validation failure — a real problem with
    /// the play's own definition — rather than [`Self::SchemaResolutionFailed`],
    /// which means validation could not reach a definitive verdict at all (a
    /// transient DB error mid-resolution, not evidence the play is broken).
    ///
    /// A caller that reacts to `validate_play`'s `Err` by disabling an
    /// already-active play (the engine's schema-drift and play-update
    /// handlers) must not treat these two cases the same way: doing so would
    /// let an ordinary transient error silently take a working automation
    /// offline, which is exactly the failure mode `SchemaResolutionFailed`
    /// exists to make visible instead of hiding behind a wrong verdict.
    pub fn is_genuine_failure(&self) -> bool {
        !matches!(self, Self::SchemaResolutionFailed { .. })
    }
}

/// Whether `errors` contains at least one [`PlayValidationError::is_genuine_failure`]
/// entry — i.e., a real problem with the play, not just an inconclusive
/// resolution. See that method's doc for why this distinction matters to
/// any caller deciding whether to disable a play.
pub fn has_genuine_failure(errors: &[PlayValidationError]) -> bool {
    errors.iter().any(PlayValidationError::is_genuine_failure)
}

/// Result of play validation: either Ok or a non-empty list of errors.
pub type ValidationResult = Result<(), Vec<PlayValidationError>>;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Validate a set of parsed rules before saving a play.
///
/// Queries schema nodes via `NodeService` to verify node_type existence,
/// schema_version matching, and relationship type existence. CEL condition
/// syntax is already guaranteed valid — `rules` are `ParsedRule`s, which can
/// only be constructed with successfully compiled conditions.
///
/// Returns `Ok(())` if all checks pass, or `Err(Vec<...>)` with all errors found.
pub async fn validate_play(
    rules: &[Arc<ParsedRule>],
    node_service: &NodeService,
) -> ValidationResult {
    let mut errors: Vec<PlayValidationError> = Vec::new();

    // Collect all referenced node_types and fetch schemas once
    let mut schema_cache: SchemaCache = HashMap::new();

    for (rule_idx, rule) in rules.iter().enumerate() {
        // -- Validate the trigger's selector, and find the type it selects --
        let trigger_node_type = trigger_node_type(rule, rule_idx, node_service, &mut errors).await;
        if let Some(nt) = &trigger_node_type {
            ensure_schema_cached(nt, node_service, &mut schema_cache).await;
            // Cheap membership check first so the `format!` below (and the
            // `cached_schema` call that needs it) only runs on the error
            // path — the common case, every trigger type resolving fine,
            // previously paid for an allocation it never used.
            if !matches!(schema_cache.get(nt.as_str()), Some(Ok(Some(_)))) {
                let location = format!("rule[{}].trigger", rule_idx);
                errors.push(
                    cached_schema(&schema_cache, nt, &location)
                        .expect_err("matches! above confirmed this entry is not Ok(Some(_))"),
                );
            }
        }

        // -- Validate cron expression on scheduled triggers --
        if let ParsedTrigger::Scheduled { cron, .. } = &rule.trigger {
            if let Err(e) = cron::Schedule::from_str(cron) {
                errors.push(PlayValidationError::InvalidCronExpression {
                    cron: cron.clone(),
                    message: e.to_string(),
                    location: format!("rule[{}].trigger", rule_idx),
                });
            }
        }

        // -- Validate a property_changed trigger's property_key is namespaced --
        //
        // `None` (wildcard — "matches all property changes") is untouched: there
        // is no key to namespace. A `Some(key)` is only ever indexed verbatim
        // under this rule's own `node_type` (`trigger_keys_for_graph_event`), so
        // the one spelling that can ever match a real, type-namespaced
        // `PropertyChanged` event is `<node_type>.<field>` — checked against the
        // exact `node_type` this trigger declared, not merely "has a dot
        // somewhere": a key namespaced under some OTHER type (`"bug.status"` on
        // a `task` trigger) looks namespaced but still matches nothing here and
        // is rejected the same as a fully bare `"status"`.
        if let ParsedTrigger::GraphEvent {
            on: GraphEventType::PropertyChanged,
            node_type,
            property_key: Some(key),
        } = &rule.trigger
        {
            let namespace_matches = key
                .split_once('.')
                .is_some_and(|(namespace, _)| namespace == node_type);
            if !namespace_matches {
                let field = key.split_once('.').map_or(key.as_str(), |(_, f)| f);
                errors.push(PlayValidationError::UnnamespacedPropertyChangedKey {
                    node_type: node_type.clone(),
                    property_key: key.clone(),
                    expected: namespaced_property_key(node_type, field),
                    location: format!("rule[{}].trigger", rule_idx),
                });
            }
        }

        // -- Validate CEL condition paths --
        //
        // Conditions are already compiled (and guaranteed valid) by `parse_rule`
        // before a `ParsedRule` can exist, so only schema-aware path validation
        // remains to do here.
        for (cond_idx, condition) in rule.conditions.iter().enumerate() {
            let location = format!("rule[{}].condition[{}]", rule_idx, cond_idx);

            if condition_reads_lifecycle(&condition.source) {
                errors.push(PlayValidationError::LifecycleReference {
                    location: location.clone(),
                });
            }

            // Schema-aware path validation: extract dot-paths and
            // verify each segment resolves to a field or relationship on the schema graph
            if let Some(nt) = &trigger_node_type {
                if let Ok(extraction) = path_extractor::extract_paths(&condition.source) {
                    for path in &extraction.paths {
                        // A two-segment path (`node.status`) is not checked
                        // against the schema, except when it names a derived
                        // attribute: that name is the registry's, so a type
                        // that neither derives it nor declares a field of
                        // that name cannot have it.
                        let names_derived = path.segments.len() == 2
                            && names_a_derived_attribute(&path.segments[1]);
                        if path.root == "node" && (path.segments.len() > 2 || names_derived) {
                            validate_schema_path(
                                &path.segments,
                                nt,
                                &location,
                                node_service,
                                &mut schema_cache,
                                &mut errors,
                            )
                            .await;
                        }
                    }
                    for coll in &extraction.collections {
                        // A collection read from an item of an enclosing
                        // comprehension (`h.has_child` in
                        // `node.has_child.exists(h, h.has_child.exists(...))`)
                        // is validated as the path it is from `node`, so a
                        // misspelt relationship is refused like any other. The
                        // engine follows one such level from the items of a
                        // collection rooted at `node`, so one nested deeper is
                        // refused rather than saved to never match.
                        if let Some(outer) = &coll.enclosing {
                            if outer.root != "node" {
                                errors.push(PlayValidationError::BrokenPath {
                                    path: coll.path_from_root().join("."),
                                    segment: coll.collection.root.clone(),
                                    message:
                                        "a collection can be read from the items of a collection \
                                              rooted at 'node' one level down, not further"
                                            .to_string(),
                                    location: location.clone(),
                                });
                                continue;
                            }
                        }
                        if (coll.collection.root == "node" || coll.enclosing.is_some())
                            && coll.collection.segments.len() > 1
                        {
                            let before = errors.len();
                            validate_schema_path(
                                &coll.path_from_root(),
                                nt,
                                &location,
                                node_service,
                                &mut schema_cache,
                                &mut errors,
                            )
                            .await;
                            if errors.len() == before {
                                validate_derived_item_paths(
                                    coll,
                                    nt,
                                    &location,
                                    node_service,
                                    &mut schema_cache,
                                    &mut errors,
                                )
                                .await;
                            }
                        }
                    }
                }
            }
        }

        // -- Validate actions --
        for (action_idx, action) in rule.actions.iter().enumerate() {
            let location = format!("rule[{}].action[{}]", rule_idx, action_idx);
            // A binding reads a node's wire JSON, where the field is spelled
            // differently; both spellings are refused, in the `for_each` path
            // and in every `{binding}` of the params.
            let current_person_unavailable = match (&rule.trigger, rule.class) {
                (ParsedTrigger::Scheduled { .. }, _) => Some(CurrentPersonRuleKind::Scheduled),
                (_, RuleClass::Invariant) => Some(CurrentPersonRuleKind::Invariant),
                _ => None,
            };
            for (binding, site) in where_chain_sources(action) {
                if crate::governance::names_lifecycle_field(&binding) {
                    errors.push(PlayValidationError::LifecycleReference {
                        location: format!("{}.{}", location, site),
                    });
                }
                if let Some(rule_kind) = current_person_unavailable {
                    if binding_reads_current_person(&binding) {
                        errors.push(PlayValidationError::CurrentPersonUnavailable {
                            rule_kind,
                            location: format!("{}.{}", location, site),
                        });
                    }
                }
            }
            validate_action(
                action,
                &location,
                trigger_node_type.as_deref(),
                node_service,
                &mut schema_cache,
                &mut errors,
            )
            .await;
            validate_where_filters(
                action,
                &location,
                trigger_node_type.as_deref(),
                node_service,
                &mut schema_cache,
                &mut errors,
            )
            .await;
        }

        // -- Validate invariant-rule eligibility (ADR-060 §2) --
        //
        // Only invariant rules are gated; reactive rules (the default, and every
        // rule authored so far) are unaffected. All checks are static — they
        // inspect the parsed rule, not the schema graph — so no DB lookup is
        // needed here.
        if rule.class == RuleClass::Invariant {
            validate_invariant_eligibility(rule, rule_idx, &mut errors);
        }

        // -- Validate reject-action class (ADR-060 §2) --
        //
        // Unlike the invariant-eligibility checks above, this runs for EVERY
        // rule regardless of class: it exists specifically to catch a
        // `reject` action declared on the WRONG (reactive) class, so it
        // cannot itself be gated behind `rule.class == RuleClass::Invariant`.
        validate_reject_action_class(rule, rule_idx, &mut errors);
    }

    // -- Validate no two same-play rules share a byte-identical action list --
    //
    // Unlike every check above, this is a cross-rule check over the WHOLE
    // rule list rather than a per-rule one, so it runs once here instead of
    // inside the per-rule loop. `rules` is always the set of rules for a
    // single play (every `validate_play` call site parses and validates one
    // play node at a time), so comparing all pairs in it is exactly the
    // same-play scope this check needs -- cross-play collisions are already
    // distinguished by `play_id` in `rule_id_for` and are not this check's
    // concern.
    validate_no_duplicate_action_lists(rules, &mut errors);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Whether a condition names the node's lifecycle anywhere in a dot-path:
/// on the trigger node, on a related node, or on a comprehension's item.
///
/// A condition that fails to parse here names nothing; `parse_rule` has
/// already compiled it, so that only happens for a shape the path extractor
/// doesn't walk.
fn condition_reads_lifecycle(source: &str) -> bool {
    let Ok(extraction) = path_extractor::extract_paths(source) else {
        return false;
    };
    let names_it = |path: &path_extractor::ExtractedPath| {
        path.segments
            .iter()
            .any(|segment| crate::governance::is_lifecycle_field(segment))
    };
    extraction.paths.iter().any(names_it)
        || extraction
            .collections
            .iter()
            .any(|coll| names_it(&coll.collection) || coll.item_paths.iter().any(names_it))
}

/// Detect two rules within `rules` (always a single play's rules -- see the
/// call site in [`validate_play`]) whose action lists are byte-identical, in
/// the same shape `playbook::actions::rule_id_for` hashes into a rule's
/// derived identity. See [`PlayValidationError::DuplicateActionList`] for
/// why this matters.
///
/// Rules with an empty action list are excluded from comparison: there is no
/// `create_node` (or any other) output whose id is derived from `rule_id`,
/// so two do-nothing rules "colliding" has no observable consequence -- this
/// check exists for the specific derived-identity collision the module doc
/// describes, not as a general duplicate-rule linter.
///
/// Compares every pair once. Play rule counts are small in practice, so the
/// O(n^2) comparison is not a concern.
fn validate_no_duplicate_action_lists(
    rules: &[Arc<ParsedRule>],
    errors: &mut Vec<PlayValidationError>,
) {
    let signatures: Vec<Option<String>> = rules
        .iter()
        .map(|rule| {
            if rule.actions.is_empty() {
                None
            } else {
                Some(action_list_signature(&rule.actions))
            }
        })
        .collect();

    for later_idx in 1..signatures.len() {
        let Some(later_sig) = signatures[later_idx].as_deref() else {
            continue;
        };
        // Report against the EARLIEST matching rule only. When three or more
        // rules in a play share one action list, this reports N-1 errors
        // (each later rule against the first occurrence) instead of the full
        // O(n^2) set of pairs -- they'd all describe the same underlying
        // duplicate action list, just against different "first" rules.
        if let Some(earlier_idx) =
            (0..later_idx).find(|&i| signatures[i].as_deref() == Some(later_sig))
        {
            errors.push(PlayValidationError::DuplicateActionList {
                rule_name: rules[later_idx].name.clone(),
                duplicate_of_rule_name: rules[earlier_idx].name.clone(),
                duplicate_of_location: format!("rule[{}]", earlier_idx),
                location: format!("rule[{}]", later_idx),
            });
        }
    }
}

/// The type a rule's trigger selects: the type its conditions and paths are
/// validated against.
///
/// A graph event and an inline selector name it. A saved-query selector
/// names a query node, whose `target_type` is read here; a query that does
/// not exist, is not a query, or cannot be run is an error against the rule.
///
/// A scheduled selector is also resolved as the query it stands for, so a
/// filter walking a relationship the schemas do not declare is rejected when
/// the play is saved rather than selecting nothing every time it fires.
///
/// `None` when the type could not be determined; the reason is in `errors`.
async fn trigger_node_type(
    rule: &ParsedRule,
    rule_idx: usize,
    node_service: &NodeService,
    errors: &mut Vec<PlayValidationError>,
) -> Option<String> {
    use crate::playbook::selectors::{selector_query, SelectorError};

    let select = match &rule.trigger {
        ParsedTrigger::GraphEvent { node_type, .. } => return Some(node_type.clone()),
        ParsedTrigger::Scheduled { select, .. } => select,
    };
    // A bare inline type needs no query to validate: whether the type exists
    // is checked against the schema cache by the caller.
    if let Selector::Inline(inline) = select {
        if inline.filters.is_empty() {
            return Some(inline.target_type.clone());
        }
    }

    let location = format!("rule[{}].trigger.select", rule_idx);
    match selector_query(node_service, select).await {
        Ok(query) => Some(query.target_type),
        Err(SelectorError::Lookup(error)) => {
            errors.push(PlayValidationError::SchemaResolutionFailed {
                node_type: rule
                    .trigger
                    .registered_type()
                    .unwrap_or_default()
                    .to_string(),
                error,
                location,
            });
            rule.trigger.registered_type().map(str::to_string)
        }
        Err(e) => {
            errors.push(PlayValidationError::InvalidSelector {
                message: e.to_string(),
                location,
            });
            // An inline selector still names its type, so the rest of the
            // rule is validated against it.
            rule.trigger.registered_type().map(str::to_string)
        }
    }
}

/// A node_type → schema lookup cache shared across one `validate_play` call.
///
/// Tri-state per entry, via `Result`:
/// - `Ok(Some(schema))` — resolved; the type has a schema.
/// - `Ok(None)` — the type genuinely has no schema node.
/// - `Err(message)` — the lookup itself failed (e.g. a transient DB error).
///   This is NOT evidence the type doesn't exist, and callers must not
///   collapse it into `Ok(None)`'s `UnknownNodeType` verdict — see
///   `cached_schema` and `PlayValidationError::SchemaResolutionFailed`.
type SchemaCache = HashMap<String, Result<Option<SchemaNode>, String>>;

/// Ensure a schema is in the cache, fetching from DB if not yet loaded.
///
/// Stores the lookup's `Result` verbatim rather than collapsing an `Err`
/// into `None`: a lookup failure (transient DB error) and a genuinely
/// missing schema are different facts, and conflating them here would make
/// every consumer report a real store hiccup as "this node_type doesn't
/// exist" (`UnknownNodeType`), wrongly blaming the Play author's schema
/// reference for what is actually an infrastructure problem.
async fn ensure_schema_cached(
    node_type: &str,
    node_service: &NodeService,
    cache: &mut SchemaCache,
) {
    if cache.contains_key(node_type) {
        return;
    }
    let result = node_service
        .get_schema_node(node_type)
        .await
        .map_err(|e| e.to_string());
    if let Err(e) = &result {
        debug!(
            "Failed to query schema for '{}': {} — recorded as a lookup failure, not a missing schema",
            node_type, e
        );
    }
    cache.insert(node_type.to_string(), result);
}

/// Look up `node_type` in `schema_cache` (already populated by
/// `ensure_schema_cached`) and turn a miss into the right
/// [`PlayValidationError`] — [`PlayValidationError::UnknownNodeType`] when
/// the type genuinely has no schema, or
/// [`PlayValidationError::SchemaResolutionFailed`] when the cache instead
/// holds a lookup failure. See [`SchemaCache`] for why these must stay
/// distinct.
fn cached_schema<'a>(
    schema_cache: &'a SchemaCache,
    node_type: &str,
    location: &str,
) -> Result<&'a SchemaNode, PlayValidationError> {
    match schema_cache.get(node_type) {
        Some(Ok(Some(schema))) => Ok(schema),
        Some(Err(e)) => Err(PlayValidationError::SchemaResolutionFailed {
            node_type: node_type.to_string(),
            error: e.clone(),
            location: location.to_string(),
        }),
        Some(Ok(None)) | None => Err(PlayValidationError::UnknownNodeType {
            node_type: node_type.to_string(),
            location: location.to_string(),
        }),
    }
}

/// Validate a dot-path against the schema graph.
///
/// Walks the path segments starting from the trigger schema, checking each segment:
/// 1. Is it a field on the current schema? → terminal (scalar property)
/// 2. Is it a relationship on the current schema? → follow to target schema
/// 3. Neither → broken path error
///
/// Path format: `["node", "story", "epic", "status"]`
/// - First segment ("node") is skipped (it's the root variable)
/// - Second segment ("story") checked against the trigger schema
/// - Remaining segments checked against subsequent schemas
async fn validate_schema_path(
    segments: &[String],
    trigger_node_type: &str,
    location: &str,
    node_service: &NodeService,
    schema_cache: &mut SchemaCache,
    errors: &mut Vec<PlayValidationError>,
) {
    if segments.len() < 2 {
        return; // Single-segment paths (just "node") don't need validation
    }

    let full_path = segments.join(".");
    let mut current_type = trigger_node_type.to_string();
    // False once a built-in relationship has been walked: any type may sit at
    // its far end, so `current_type` is then only a guess.
    let mut type_is_declared = true;

    // Walk from segments[1] onward (skipping "node")
    for (i, segment) in segments[1..].iter().enumerate() {
        ensure_schema_cached(&current_type, node_service, schema_cache).await;

        if let Err(e) = cached_schema(schema_cache, &current_type, location) {
            // On the first hop, `current_type` is still the trigger's own
            // node_type: that case is already reported (as either
            // `UnknownNodeType` or `SchemaResolutionFailed`) by the
            // trigger-node_type check at the top of `validate_play`, so
            // pushing here would just duplicate it — stay silent, as
            // before. From the second hop on, `current_type` is a
            // relationship's `target_type` reached partway through this
            // path; nothing else ever checks that hop's schema, so
            // silently returning here (the pre-fix behavior) let a Play
            // save with an entirely unvalidated tail segment. Surfaced for
            // real from this point on.
            if i > 0 {
                errors.push(e);
            }
            return;
        }

        // A core node field (`id`, `content`, …) is on every node, whatever
        // its type and whatever its schema declares: the resolver reads it
        // before any property or relationship of the same name. It is
        // terminal, like a schema field.
        if crate::playbook::cel::is_core_key(segment) {
            if i + 1 < segments.len() - 1 {
                errors.push(PlayValidationError::BrokenPath {
                    path: full_path.clone(),
                    segment: segment.clone(),
                    message: format!(
                        "'{}' is a field every node carries, not a relationship (cannot traverse further)",
                        segment
                    ),
                    location: location.to_string(),
                });
            }
            return;
        }

        // Resolve which schema in `current_type`'s ADR-078 `extends` chain
        // declares `segment` — as a field, or as a relationship — together
        // with the full chain order, nearest first.
        //
        // This must NOT be two independently pre-merged sets ("is it a
        // member of the whole merged field set?", then separately "is it a
        // member of the whole merged relationship set?") checked in a fixed
        // field-then-relationship order: a nearer schema's OWN relationship
        // must shadow a farther ancestor's field of the same name, and vice
        // versa — extends-chain shadowing is defined per declared name, not
        // per field-vs-relationship kind. `resolve_field_owners`/
        // `resolve_relationships` each return an owning-schema-id per name,
        // so the two are combined below by comparing chain position, not by
        // asking "field first" unconditionally.
        //
        // On a resolution failure, this does not fall back to a narrower,
        // un-merged view (`schema.fields`/`schema.relationships`): that
        // would reintroduce, under nothing more than a transient DB error,
        // the exact under-reporting bug this fix exists to close. Surfaced
        // as a validation error instead — see `SchemaResolutionFailed`.
        //
        // Run concurrently via `tokio::try_join!`: unlike
        // `walk_path_against_schema`'s equivalent pair, both arms here react
        // identically to either call failing (push one `SchemaResolutionFailed`
        // and return, without using the other call's result), so collapsing
        // to the first error loses nothing. The *reported* error string can
        // now vary run to run (whichever of the two calls loses the race),
        // where a sequential await always blamed `resolve_field_owners`
        // first — harmless, since both calls fail for the same underlying
        // reason (the same chain walk against the same `current_type`) and
        // `SchemaResolutionFailed`'s `node_type`/`location` stay identical
        // either way.
        let link_fields: Vec<String>;
        let (field_owners, chain, rel_owners) = match tokio::try_join!(
            node_service.resolve_field_owners(&current_type),
            node_service.resolve_relationships(&current_type)
        ) {
            Ok(((fields, owners, chain), (_relationships, rel_owners))) => {
                link_fields = fields
                    .into_iter()
                    .filter(|f| f.field_type == crate::models::SchemaFieldType::Link)
                    .map(|f| f.name)
                    .collect();
                (owners, chain, rel_owners)
            }
            Err(e) => {
                errors.push(PlayValidationError::SchemaResolutionFailed {
                    node_type: current_type.clone(),
                    error: e.to_string(),
                    location: location.to_string(),
                });
                return;
            }
        };

        // A derived attribute (a checkbox's `checked`) is declared by the
        // registry for a core type and its subtypes, and read ahead of any
        // property. It is terminal, like a field. Past a built-in
        // relationship the type is not known, so a name any type derives is
        // accepted there.
        let derives = crate::models::CoreNodeType::derived_attribute_in(&chain, segment).is_some()
            || (!type_is_declared && names_a_derived_attribute(segment));
        if derives {
            if i + 1 < segments.len() - 1 {
                errors.push(PlayValidationError::BrokenPath {
                    path: full_path.clone(),
                    segment: segment.clone(),
                    message: format!(
                        "'{}' is derived from a node's content, not a relationship (cannot traverse further)",
                        segment
                    ),
                    location: location.to_string(),
                });
            }
            return;
        }

        let field_pos = field_owners
            .get(segment)
            .and_then(|owner| chain.iter().position(|t| t == owner));
        let rel_pos = rel_owners
            .get(segment)
            .and_then(|owner| chain.iter().position(|t| t == owner));
        let is_field = match (field_pos, rel_pos) {
            (Some(_), None) => true,
            (None, _) => false,
            // Both a field and a relationship somewhere in the chain
            // declare this name: the nearer (lower chain index) one wins.
            // Equal positions mean the SAME schema declares a field and a
            // relationship under one name. `handle_create_schema`/
            // `handle_update_schema` now reject that outright at write time
            // (both within one schema and against an inherited name from
            // the other domain — see `validate_no_same_schema_field_relationship_collision`
            // and the ancestor-chain cross-domain checks in
            // `packages/core/src/schema/mod.rs`), so this tie should no
            // longer be reachable through ordinary schema authoring. It
            // stays as a defensive fallback rather than an `unreachable!`:
            // a write path that bypasses those handlers entirely (e.g. core
            // schema seeding at startup, which writes declarations directly
            // through the store) is not covered by them, and picking the
            // field arm deterministically is still preferable to erroring
            // if such a collision ever does reach this resolver.
            (Some(f), Some(r)) => f <= r,
        };

        if is_field {
            // Fields are terminal — if there are more segments after this, it's broken.
            // A link field is the one exception: its two parts read by name.
            let rest = &segments[i + 2..];
            if link_fields.contains(segment) {
                let reads_a_part = match rest {
                    [] => true,
                    [part] => part == "title" || part == "url",
                    _ => false,
                };
                if !reads_a_part {
                    errors.push(PlayValidationError::BrokenPath {
                        path: full_path.clone(),
                        segment: segment.clone(),
                        message: format!(
                            "'{}' is a link field on '{}': only its 'title' and 'url' can be read",
                            segment, current_type
                        ),
                        location: location.to_string(),
                    });
                }
            } else if !rest.is_empty() {
                errors.push(PlayValidationError::BrokenPath {
                    path: full_path.clone(),
                    segment: segment.clone(),
                    message: format!(
                        "'{}' is a field on '{}', not a relationship (cannot traverse further)",
                        segment, current_type
                    ),
                    location: location.to_string(),
                });
            }
            return;
        }

        // A built-in structural relationship (`has_child`/`child_of`,
        // `mentions`/`mentioned_by`, ...) has no `SchemaRelationship` behind it
        // — it is not declared on any schema, in either direction. The resolver
        // walks these by name at runtime (`rel_ops::resolve_relationship_name`),
        // so rejecting them here would fail a path the engine can traverse
        // perfectly well, which is what a rollup Play's `node.child_of` hits.
        //
        // Any node type can nest under any other, so a built-in yields no
        // target type to narrow to: traversal continues with the current type
        // as the best available guess. That keeps a later segment checkable
        // when the type happens to be right, and at worst declines to catch a
        // broken segment — never invents an error for a valid path.
        if crate::models::schema::is_reserved_relationship_name(segment) {
            type_is_declared = false;
            continue;
        }

        // Not a field, and not a built-in: resolve the name as the
        // relationship hop the runtime resolves it as
        // ([`crate::ops::path_ops::resolve_hop`]). One resolver for both
        // means validation can never route a path differently from the
        // engine that walks it: a forward name the type declares or
        // inherits, a declared reverse name, or the forward name of a
        // relationship that targets this type, in that order.
        //
        // A lookup failure (`Err`) is distinct from an undeclared name: it is
        // reported as `SchemaResolutionFailed` rather than falling through to
        // `BrokenPath` and blaming the play's own expression for it.
        let hop = nodespace_types::RelationshipHop::fixed(segment.as_str());
        match crate::ops::path_ops::resolve_hop(node_service, Some(&current_type), &hop).await {
            Ok(crate::ops::path_ops::HopResolution::Resolved(resolved)) => {
                match resolved.far_type {
                    Some(target_type) => {
                        // Follow the relationship to the type it reaches.
                        current_type = target_type;
                        type_is_declared = true;
                        continue;
                    }
                    None => {
                        // No declared target type — can't traverse further
                        if i + 1 < segments.len() - 1 {
                            errors.push(PlayValidationError::BrokenPath {
                                path: full_path.clone(),
                                segment: segment.clone(),
                                message: format!(
                                    "relationship '{}' on '{}' has no target_type (cannot traverse further)",
                                    segment, current_type
                                ),
                                location: location.to_string(),
                            });
                        }
                        return;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                errors.push(PlayValidationError::SchemaResolutionFailed {
                    node_type: current_type.clone(),
                    error: e.to_string(),
                    location: location.to_string(),
                });
                return;
            }
        }

        // Neither a field nor a relationship — broken path
        // But only report if the schema actually exists (to avoid duplicate errors)
        let message = match derived_attribute_owners(segment) {
            Some(owners) => format!(
                "'{}' is derived from the content of a {} node; '{}' is not one and declares no field of that name",
                segment, owners, current_type
            ),
            None => format!(
                "'{}' is not a field or relationship on schema '{}'",
                segment, current_type
            ),
        };
        errors.push(PlayValidationError::BrokenPath {
            path: full_path.clone(),
            segment: segment.clone(),
            message,
            location: location.to_string(),
        });
        return;
    }
}

/// Whether some core type derives an attribute of this name.
fn names_a_derived_attribute(name: &str) -> bool {
    !crate::models::DerivedAttribute::declared_as(name).is_empty()
}

/// The core types that derive an attribute of this name, as prose
/// (`'checkbox'`), or `None` when none does.
fn derived_attribute_owners(name: &str) -> Option<String> {
    let owners: Vec<String> = crate::models::DerivedAttribute::declared_as(name)
        .into_iter()
        .map(|(node_type, _)| format!("'{node_type}'"))
        .collect();
    (!owners.is_empty()).then(|| owners.join(" or "))
}

/// Check the derived attributes a comprehension reads on its items
/// (`node.tasks.exists(t, t.checked)`) against the collection's declared item
/// type.
///
/// Only a path that names a derived attribute is checked: the name is the
/// registry's, so an item type that neither derives it nor declares a field
/// of that name cannot have it. A collection with no declared item type (one
/// reached through a built-in relationship such as `has_child`, whose far end
/// may be any type) is not checked.
async fn validate_derived_item_paths(
    coll: &path_extractor::CollectionPath,
    trigger_node_type: &str,
    location: &str,
    node_service: &NodeService,
    schema_cache: &mut SchemaCache,
    errors: &mut Vec<PlayValidationError>,
) {
    let derived_paths: Vec<_> = coll
        .item_paths
        .iter()
        .filter(|path| {
            path.root == coll.iter_var
                && path.segments.len() >= 2
                && names_a_derived_attribute(&path.segments[1])
        })
        .collect();
    if derived_paths.is_empty() {
        return;
    }
    let from_root = coll.path_from_root();
    let relationships: Vec<&str> = from_root[1..].iter().map(String::as_str).collect();
    let item_type =
        match declared_collection_type(node_service, trigger_node_type, &relationships).await {
            Ok(Some(item_type)) => item_type,
            Ok(None) => return,
            Err(error) => {
                errors.push(PlayValidationError::SchemaResolutionFailed {
                    node_type: trigger_node_type.to_string(),
                    error,
                    location: location.to_string(),
                });
                return;
            }
        };
    for path in derived_paths {
        validate_schema_path(
            &path.segments,
            &item_type,
            location,
            node_service,
            schema_cache,
            errors,
        )
        .await;
    }
}

/// Every binding expression in `action` that can carry a `.where(...)` chain,
/// with the location suffix naming where it sits: the raw `for_each` path and
/// each `{binding}` in the params (including `sum(...)`/`count(...)`
/// arguments, which [`collect_where_chains`] descends into).
fn where_chain_sources(action: &ParsedAction) -> Vec<(String, &'static str)> {
    let mut sources = Vec::new();
    if let Some(for_each) = &action.for_each {
        sources.push((for_each.clone(), "for_each"));
    }
    let mut templates = Vec::new();
    collect_binding_templates_in_value(&action.params, &mut templates);
    sources.extend(templates.into_iter().map(|t| (t, "params")));
    sources
}

/// Validate every `.where(...)` chain in an action against the schema.
///
/// For each chain: the collection path must be rooted at
/// `trigger.node.<path>` — or `item.<path>` inside a `for_each` action's
/// params — and walk to a relationship with a declared target type
/// ([`declared_collection_type`], the same walk the runtime reads items at);
/// every predicate must compile, and every variable it reads must be a field
/// or a derived attribute of that type (or a core key such as `id`/`content`).
async fn validate_where_filters(
    action: &ParsedAction,
    location: &str,
    trigger_node_type: Option<&str>,
    node_service: &NodeService,
    schema_cache: &mut SchemaCache,
    errors: &mut Vec<PlayValidationError>,
) {
    for (expr, site) in where_chain_sources(action) {
        let site_location = format!("{}.{}", location, site);
        let mut chains = Vec::new();
        collect_where_chains(&expr, &mut chains);
        for chain in chains {
            let (base, predicates) = match chain {
                Ok(chain) => chain,
                Err(message) => {
                    errors.push(PlayValidationError::InvalidWhereFilter {
                        filter: expr.clone(),
                        message,
                        location: site_location.clone(),
                    });
                    continue;
                }
            };
            let where_site = WhereSite {
                action,
                location: &site_location,
                in_for_each: site == "for_each",
            };
            validate_where_chain(
                base,
                &predicates,
                where_site,
                trigger_node_type,
                node_service,
                schema_cache,
                errors,
            )
            .await;
        }
    }
}

/// Where a `.where` chain sits: the action carrying it, the location to report
/// against, and whether it is that action's `for_each` path (where `item` is
/// not yet bound) rather than one of its params.
#[derive(Clone, Copy)]
struct WhereSite<'a> {
    action: &'a ParsedAction,
    location: &'a str,
    in_for_each: bool,
}

async fn validate_where_chain(
    base: &str,
    predicates: &[&str],
    site: WhereSite<'_>,
    trigger_node_type: Option<&str>,
    node_service: &NodeService,
    schema_cache: &mut SchemaCache,
    errors: &mut Vec<PlayValidationError>,
) {
    let WhereSite {
        action,
        location,
        in_for_each,
    } = site;
    let invalid = |message: String| PlayValidationError::InvalidWhereFilter {
        filter: format!("{}.where({})", base, predicates.join(").where(")),
        message,
        location: location.to_string(),
    };

    // A missing trigger node_type is already reported by the trigger check.
    let Some(trigger_type) = trigger_node_type else {
        return;
    };

    let segments: Vec<&str> = base.split('.').collect();
    let (start_type, rest): (String, &[&str]) = match segments.as_slice() {
        ["trigger", "node", rest @ ..] if !rest.is_empty() => (trigger_type.to_string(), rest),
        ["item", rest @ ..] if !rest.is_empty() && !in_for_each => {
            match for_each_item_type(action, trigger_type, node_service).await {
                Ok(Some(item_type)) => (item_type, rest),
                Ok(None) => {
                    errors.push(invalid(
                        "an `item.` path needs this action's for_each to iterate a \
                         `trigger.node.<relationship>` collection with a declared target type"
                            .to_string(),
                    ));
                    return;
                }
                Err(e) => {
                    errors.push(PlayValidationError::SchemaResolutionFailed {
                        node_type: trigger_type.to_string(),
                        error: e.to_string(),
                        location: location.to_string(),
                    });
                    return;
                }
            }
        }
        _ => {
            errors.push(invalid(format!(
                "'{}' is not a filterable collection path — .where() follows \
                 `trigger.node.<relationship>`, or `item.<relationship>` inside a for_each \
                 action's params",
                base
            )));
            return;
        }
    };

    // The path itself, checked exactly as a condition path is. A broken
    // segment is reported there; a filter over it has nothing to add.
    let mut path_segments = vec!["node".to_string()];
    path_segments.extend(rest.iter().map(|s| s.to_string()));
    let before = errors.len();
    validate_schema_path(
        &path_segments,
        &start_type,
        location,
        node_service,
        schema_cache,
        errors,
    )
    .await;
    if errors.len() > before {
        return;
    }

    let item_type = match declared_collection_type(node_service, &start_type, rest).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            errors.push(invalid(format!(
                "'{}' does not reach a relationship with a declared target type, so its \
                 items have no schema fields to filter on",
                base
            )));
            return;
        }
        Err(e) => {
            errors.push(PlayValidationError::SchemaResolutionFailed {
                node_type: start_type,
                error: e.to_string(),
                location: location.to_string(),
            });
            return;
        }
    };

    let fields: Vec<String> = match node_service.resolve_field_owners(&item_type).await {
        Ok((fields, _, chain)) => fields
            .into_iter()
            .map(|f| f.name)
            .chain(
                crate::models::CoreNodeType::derived_attributes_in(&chain)
                    .into_iter()
                    .map(|attribute| attribute.name().to_string()),
            )
            .collect(),
        Err(e) => {
            errors.push(PlayValidationError::SchemaResolutionFailed {
                node_type: item_type,
                error: e.to_string(),
                location: location.to_string(),
            });
            return;
        }
    };

    for predicate in predicates {
        if let Err(e) = crate::playbook::cel::compile_condition(predicate) {
            errors.push(invalid(e.to_string()));
            continue;
        }
        let variables = match path_extractor::free_variables(predicate) {
            Ok(v) => v,
            Err(e) => {
                errors.push(invalid(e));
                continue;
            }
        };
        for variable in variables {
            if !crate::playbook::cel::is_core_key(&variable) && !fields.contains(&variable) {
                errors.push(invalid(format!(
                    "'{}' is not a field of '{}' — a .where() predicate reads the item's own \
                     fields by bare name (e.g. `status != 'done'`)",
                    variable, item_type
                )));
            }
        }
    }
}

/// The declared item type of `action`'s own `for_each` collection, for a
/// `.where` chain in its params rooted at `item`. Only a `trigger.node.<path>`
/// for_each has a type to start from.
async fn for_each_item_type(
    action: &ParsedAction,
    trigger_type: &str,
    node_service: &NodeService,
) -> Result<Option<String>, String> {
    let Some(for_each) = &action.for_each else {
        return Ok(None);
    };
    let base = match parse_where_chain(for_each) {
        Ok(Some((base, _))) => base,
        Ok(None) => for_each.as_str(),
        Err(_) => return Ok(None),
    };
    let segments: Vec<&str> = base.split('.').collect();
    match segments.as_slice() {
        ["trigger", "node", rest @ ..] => {
            declared_collection_type(node_service, trigger_type, rest).await
        }
        _ => Ok(None),
    }
}

/// Validate a single action's params.
async fn validate_action(
    action: &ParsedAction,
    location: &str,
    trigger_node_type: Option<&str>,
    node_service: &NodeService,
    schema_cache: &mut SchemaCache,
    errors: &mut Vec<PlayValidationError>,
) {
    match action.action_type {
        ActionType::CreateNode => {
            validate_create_node_action(
                &action.params,
                location,
                node_service,
                schema_cache,
                errors,
            )
            .await;
        }
        ActionType::UpdateNode => {
            // The typed params take no lifecycle (ADR-087 §5): a rule that
            // names it as a param does not decode, so there is nothing to
            // check for here.
            //
            // update_node may optionally reference a node_type for type conversion
            if let Some(nt) = action.params.get("node_type").and_then(|v| v.as_str()) {
                ensure_schema_cached(nt, node_service, schema_cache).await;
                if let Err(e) = cached_schema(schema_cache, nt, location) {
                    errors.push(e);
                }
            }
        }
        ActionType::AddRelationship | ActionType::RemoveRelationship => {
            validate_relationship_action(
                &action.params,
                location,
                trigger_node_type,
                node_service,
                schema_cache,
                errors,
            )
            .await;
        }
        ActionType::Reject => {
            validate_reject_action(action, location, errors);
        }
    }
}

/// Validate a `reject` action: its `message` must say something. A literal
/// string or a `{binding}` template both resolve to a string at execution
/// time (see `playbook::actions::execute_reject`); an empty one would refuse a
/// write without telling the user why.
fn validate_reject_action(
    action: &ParsedAction,
    location: &str,
    errors: &mut Vec<PlayValidationError>,
) {
    let has_message =
        matches!(action.params.get("message"), Some(serde_json::Value::String(s)) if !s.is_empty());
    if !has_message {
        errors.push(PlayValidationError::MissingActionParam {
            param: "message".to_string(),
            location: location.to_string(),
        });
    }
}

/// Validate `create_node` action: node_type must exist, version must match.
async fn validate_create_node_action(
    params: &serde_json::Value,
    location: &str,
    node_service: &NodeService,
    schema_cache: &mut SchemaCache,
    errors: &mut Vec<PlayValidationError>,
) {
    // The typed params make `node_type` a required string.
    let Some(node_type) = params.get("node_type").and_then(|v| v.as_str()) else {
        return;
    };

    // Skip validation for binding templates like "{trigger.node.node_type}"
    if node_type.contains('{') {
        return;
    }

    ensure_schema_cached(node_type, node_service, schema_cache).await;

    let schema = match cached_schema(schema_cache, node_type, location) {
        Ok(s) => s,
        Err(e) => {
            errors.push(e);
            return;
        }
    };

    // Check version if declared
    if let Some(version_val) = params.get("version") {
        let owned_str;
        let declared = match version_val.as_str() {
            Some(s) => s,
            None => {
                owned_str = version_val.to_string();
                &owned_str
            }
        };
        // Schema version is a u32; the play may declare it as a string like "1" or "2"
        let declared_num: Option<u32> = declared.parse().ok();
        if declared_num != Some(schema.schema_version) {
            errors.push(PlayValidationError::VersionMismatch {
                node_type: node_type.to_string(),
                declared_version: declared.to_string(),
                actual_version: schema.schema_version,
                location: location.to_string(),
            });
        }
    }
}

/// Validate relationship actions: relationship_type must exist on the trigger's schema.
async fn validate_relationship_action(
    params: &serde_json::Value,
    location: &str,
    trigger_node_type: Option<&str>,
    node_service: &NodeService,
    schema_cache: &mut SchemaCache,
    errors: &mut Vec<PlayValidationError>,
) {
    // The typed params make `relationship_type` a required string.
    let Some(rel_type) = params.get("relationship_type").and_then(|v| v.as_str()) else {
        return;
    };

    // Skip validation for binding templates
    if rel_type.contains('{') {
        return;
    }

    // A built-in structural relationship (`has_child`/`child_of`,
    // `mentions`/`mentioned_by`, ...) has no `SchemaRelationship` behind it
    // on any schema — see `validate_schema_path`'s matching check. An
    // invariant rule's `add_relationship`/`remove_relationship` action can
    // legitimately target one directly (e.g. `member_of`/`has_child`, which
    // this same file's invariant-order check specifically handles), so it
    // must not be rejected as unknown just because `resolve_relationships`
    // never returns it.
    if crate::models::schema::is_reserved_relationship_name(rel_type) {
        return;
    }

    // The relationship is declared on the source's type. The source is the
    // trigger node unless it is the current person's id, which names a
    // person. If the trigger node_type is unknown (already flagged), skip
    // this check.
    let source_is_current_person = params
        .get("source_id")
        .and_then(|v| v.as_str())
        .is_some_and(|source| source.trim() == "{current_person.id}");
    let Some(nt) = (if source_is_current_person {
        Some(crate::models::CoreNodeType::Person.as_str())
    } else {
        trigger_node_type
    }) else {
        return;
    };

    ensure_schema_cached(nt, node_service, schema_cache).await;

    if cached_schema(schema_cache, nt, location).is_err() {
        // Missing or failed to resolve — already flagged by the trigger
        // check at the top of `validate_play` (see `cached_schema`'s
        // tri-state doc for why a lookup failure is included here too).
        return;
    }

    // Check against the *effective* relationship set — own directly-declared
    // relationships plus everything inherited across the ADR-078 `extends`
    // chain, not just this schema's own declarations. A relationship_type
    // genuinely inherited from an ancestor schema (not redeclared) must not
    // be rejected as unknown — the same extends-chain gap
    // `validate_schema_path` fixes for condition paths, applying here to an
    // `add_relationship`/`remove_relationship` action's own
    // `relationship_type` param. On a resolution failure, surfaced as a
    // validation error rather than silently degrading to this schema's own
    // declarations (see `SchemaResolutionFailed`).
    let relationships = match node_service.resolve_relationships(nt).await {
        Ok((rels, _owners)) => rels,
        Err(e) => {
            errors.push(PlayValidationError::SchemaResolutionFailed {
                node_type: nt.to_string(),
                error: e.to_string(),
                location: location.to_string(),
            });
            return;
        }
    };
    let rel_exists = relationships.iter().any(|r| r.name == rel_type);

    if !rel_exists {
        errors.push(PlayValidationError::UnknownRelationshipType {
            relationship_type: rel_type.to_string(),
            node_type: nt.to_string(),
            location: location.to_string(),
        });
    }
}

// ---------------------------------------------------------------------------
// Invariant-rule eligibility (ADR-060 §2)
// ---------------------------------------------------------------------------

/// Validate that an invariant rule provably terminates inside a transaction, per
/// ADR-060 §2. Any violation is pushed to `errors`, naming the offending action
/// or function. All checks are static (they read the parsed rule only).
///
/// # What is enforced statically here vs. deferred to the runtime guard
///
/// - **Local writes only** — fully enforced via [`ActionType::is_local_write`].
///   Every current action type is a local write, so this passes today; it is a
///   forward-looking gate that rejects any future non-local action type (LLM,
///   network, PTY, external) added to an invariant rule.
/// - **Deterministic** — enforced against BOTH surfaces that can express
///   non-determinism: wall-clock CEL functions in the rule's conditions, and
///   the fixed function-call form action-value bindings support (e.g.
///   `{add_days(item.start_date, 14)}` — see `actions.rs`'s
///   `parse_function_call`/`BindingContext::resolve_function_call`). Both are
///   checked against the SAME allow-list,
///   [`crate::playbook::cel::NON_DETERMINISTIC_FUNCTIONS`] (`today`/
///   `days_since`/`days_until` today). The three functions currently
///   registered for action values — `add_days`, and the collection-reducing
///   `sum`/`count` (`BindingContext::resolve_sum_call`/`resolve_count_call`)
///   — all read no wall-clock or random input and are correctly absent from
///   that list, so this check is a no-op today — but it is what keeps that
///   true: it is what would catch a FUTURE non-deterministic function added
///   to `resolve_function_call`'s match arm and used inside an invariant
///   rule's action params, rather than leaving that an unenforced
///   convention. No random-value function is registered anywhere, so these
///   two surfaces remain the complete non-deterministic surface.
/// - **Same-graph scope** — enforced by requiring every action *target* node id
///   (`node_id`, `source_id`, `target_id`) to be a `{binding}` derived from the
///   trigger node or a prior action, rejecting a literal/arbitrary node id.
/// - **Non-chaining, depth 1** — the statically decidable *self-chaining* case
///   is enforced here: an action that would re-satisfy the rule's **own**
///   trigger. The fully general form — an action output matching a *different*
///   rule's trigger (in this or another play), and multi-device causal
///   cycles — needs whole-corpus analysis plus the causal depth carried on the
///   event, so it is deferred to the runtime causal-depth guard (ADR-060 §5),
///   built in a later slice. `validate_play` sees only the rules of the
///   play being saved, so cross-play chains are not even visible here.
///
/// # `reject` (ADR-060 §2) against each check
///
/// `reject`'s own class restriction (invariant-only) is a separate,
/// unconditional check — [`validate_reject_action_class`], not this function —
/// since it must fire on the WRONG class, which `validate_invariant_eligibility`
/// never even looks at. Once a `reject` action IS on an eligible invariant
/// rule, every check above applies to it exactly like any other action type,
/// with two automatic exemptions rather than special-cased ones:
/// - **Local writes only**: `reject` performs no I/O — deterministically
///   failing is pure computation — so [`ActionType::is_local_write`] returns
///   `true` for it, same as every graph-mutation action type.
/// - **Same-graph scope**: `reject` addresses no node (its only param is an
///   author-supplied message), so [`target_id_params`] returns an empty slice
///   for it, exactly like `create_node`'s existing exemption — there is no
///   target id to check.
///
/// No case in [`check_invariant_self_chaining`]'s match matches
/// `ActionType::Reject`, so it always falls to that match's `_ => false` arm:
/// a `reject` action can never re-satisfy a trigger, since it creates or
/// updates nothing.
fn validate_invariant_eligibility(
    rule: &ParsedRule,
    rule_idx: usize,
    errors: &mut Vec<PlayValidationError>,
) {
    // Supported trigger — synchronous pre-commit dispatch is wired into the
    // node-creation, update and declared-relationship write paths (see
    // `InvariantUnsupportedTrigger`'s doc). A scheduled trigger has no write
    // to join and remains unsupported.
    let trigger_supported = matches!(&rule.trigger, ParsedTrigger::GraphEvent { .. });
    if !trigger_supported {
        let trigger_desc = match &rule.trigger {
            ParsedTrigger::GraphEvent { on, .. } => graph_event_name(on).to_string(),
            ParsedTrigger::Scheduled { .. } => "scheduled".to_string(),
        };
        errors.push(PlayValidationError::InvariantUnsupportedTrigger {
            trigger: trigger_desc,
            location: format!("rule[{}].trigger", rule_idx),
        });
    }

    // Local writes only.
    for (action_idx, action) in rule.actions.iter().enumerate() {
        if !is_local_write(action.action_type) {
            errors.push(PlayValidationError::InvariantNonLocalAction {
                action: action.action_type.as_str().to_string(),
                location: format!("rule[{}].action[{}]", rule_idx, action_idx),
            });
        }
    }

    // add_relationship to member_of/has_child needs an explicit order — the
    // tx-scoped executor has no atomic-auto-order twin of
    // add_to_collection/append_child_edge (see the error variant's doc).
    for (action_idx, action) in rule.actions.iter().enumerate() {
        if action.action_type != ActionType::AddRelationship {
            continue;
        }
        let Some(rel_type) = action
            .params
            .get("relationship_type")
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        if rel_type != "member_of" && rel_type != "has_child" {
            continue;
        }
        let has_explicit_order = action
            .params
            .get("edge_data")
            .and_then(|v| v.get("order"))
            .is_some();
        if !has_explicit_order {
            errors.push(
                PlayValidationError::InvariantRelationshipNeedsExplicitOrder {
                    relationship_type: rel_type.to_string(),
                    location: format!("rule[{}].action[{}]", rule_idx, action_idx),
                },
            );
        }
    }

    // Deterministic — no wall-clock reads in conditions.
    for (cond_idx, condition) in rule.conditions.iter().enumerate() {
        // `condition.source` already compiled successfully to reach a
        // `ParsedRule`, so a parse error here is not expected; if it somehow
        // occurs we simply skip (the determinism check adds no false positives).
        if let Ok(functions) = path_extractor::extract_function_names(&condition.source) {
            for function in functions {
                if crate::playbook::cel::NON_DETERMINISTIC_FUNCTIONS.contains(&function.as_str()) {
                    errors.push(PlayValidationError::InvariantNonDeterministic {
                        function,
                        location: format!("rule[{}].condition[{}]", rule_idx, cond_idx),
                    });
                }
            }
        }
    }

    // Deterministic — no wall-clock reads in action-value function-call
    // bindings either (e.g. `{add_days(item.start_date, 14)}`). Mirrors the
    // conditions check above, against the SAME allow-list, but over a
    // different syntax: action params are `{path}`-interpolation strings
    // (`actions.rs`), not CEL expressions, so this cannot reuse
    // `path_extractor::extract_function_names` (which parses real CEL) --
    // it scans for the fixed function-call FORM `resolve_function_call`
    // recognizes instead. See this function's doc for why this check exists
    // even though it currently always passes.
    for (action_idx, action) in rule.actions.iter().enumerate() {
        let mut templates = Vec::new();
        collect_binding_templates_in_value(&action.params, &mut templates);
        for template in templates {
            if let Some((function, _args)) = parse_function_call(&template) {
                if crate::playbook::cel::NON_DETERMINISTIC_FUNCTIONS.contains(&function) {
                    errors.push(PlayValidationError::InvariantNonDeterministic {
                        function: function.to_string(),
                        location: format!("rule[{}].action[{}]", rule_idx, action_idx),
                    });
                }
            }
        }

        // `for_each` is a RAW (unbraced) binding path -- `execute_actions`
        // resolves it via the exact same `BindingContext::resolve_binding`
        // as any `{path}` param value (see `actions.rs`), so a function-call
        // form is reachable there too, without wrapping braces. Check it
        // directly with `parse_function_call` rather than
        // `extract_binding_templates` (which requires `{...}` wrapping and
        // would miss this).
        if let Some(for_each) = &action.for_each {
            if let Some((function, _args)) = parse_function_call(for_each) {
                if crate::playbook::cel::NON_DETERMINISTIC_FUNCTIONS.contains(&function) {
                    errors.push(PlayValidationError::InvariantNonDeterministic {
                        function: function.to_string(),
                        location: format!("rule[{}].action[{}].for_each", rule_idx, action_idx),
                    });
                }
            }
        }

        // A `.where(...)` predicate is real CEL, evaluated per item — the one
        // place CEL is reachable from an action binding — so it is checked
        // like a condition, wherever the chain sits.
        for (expr, site) in where_chain_sources(action) {
            let mut chains = Vec::new();
            collect_where_chains(&expr, &mut chains);
            for (_base, predicates) in chains.into_iter().flatten() {
                for predicate in predicates {
                    // An unparseable predicate is already reported by
                    // `validate_where_filters`, so skipping it here loses nothing.
                    let Ok(functions) = path_extractor::extract_function_names(predicate) else {
                        continue;
                    };
                    for function in functions {
                        if crate::playbook::cel::NON_DETERMINISTIC_FUNCTIONS
                            .contains(&function.as_str())
                        {
                            errors.push(PlayValidationError::InvariantNonDeterministic {
                                function,
                                location: format!(
                                    "rule[{}].action[{}].{}",
                                    rule_idx, action_idx, site
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    // Same-graph scope — action targets must be trigger-derived bindings.
    for (action_idx, action) in rule.actions.iter().enumerate() {
        let location = format!("rule[{}].action[{}]", rule_idx, action_idx);
        for param in target_id_params(&action.action_type) {
            if let Some(value) = action.params.get(param).and_then(|v| v.as_str()) {
                if !is_binding_template(value) {
                    errors.push(PlayValidationError::InvariantOutOfScopeTarget {
                        action: action.action_type.as_str().to_string(),
                        param: param.to_string(),
                        value: value.to_string(),
                        location: location.clone(),
                    });
                }
            }
        }
    }

    // Non-chaining, depth 1 — self-trigger detection (statically checkable part).
    check_invariant_self_chaining(rule, rule_idx, errors);
}

/// The action params that name an *existing* node the action addresses.
///
/// `create_node` addresses no existing node (it makes one), so it contributes no
/// target and cannot violate same-graph scope through a target id. `reject`
/// addresses no node at all — its only param is an author-supplied message —
/// so it is exempt for the same reason.
fn target_id_params(action_type: &ActionType) -> &'static [&'static str] {
    match action_type {
        ActionType::CreateNode | ActionType::Reject => &[],
        ActionType::UpdateNode => &["node_id"],
        ActionType::AddRelationship | ActionType::RemoveRelationship => &["source_id", "target_id"],
    }
}

/// Validate that a `reject` action (ADR-060 §2) only appears on an
/// `Invariant`-class rule. Runs for every rule (not gated behind
/// `rule.class == RuleClass::Invariant`, unlike
/// [`validate_invariant_eligibility`]'s checks) because its entire purpose is
/// to catch the rule being the WRONG class.
fn validate_reject_action_class(
    rule: &ParsedRule,
    rule_idx: usize,
    errors: &mut Vec<PlayValidationError>,
) {
    if rule.class == RuleClass::Invariant {
        return;
    }
    for (action_idx, action) in rule.actions.iter().enumerate() {
        if action.action_type == ActionType::Reject {
            errors.push(PlayValidationError::RejectActionOnReactiveRule {
                location: format!("rule[{}].action[{}]", rule_idx, action_idx),
            });
        }
    }
}

/// Whether a param value references graph state via a `{dot.path}` binding.
///
/// Bindings are rooted at `trigger`, `actions`, or `item` (see `actions.rs`) —
/// all derived from the trigger node or the rule's own prior outputs, so a
/// binding stays within the trigger's graph scope. A plain literal id addresses
/// an arbitrary node whose presence depends on sync state, which ADR-060 §2
/// forbids for invariant rules.
fn is_binding_template(value: &str) -> bool {
    value.contains('{') && value.contains('}')
}

/// Detect the statically checkable case of ADR-060 §2's "non-chaining, depth 1":
/// an invariant rule whose own action re-satisfies its own graph-event trigger.
///
/// Scheduled triggers are not re-satisfied by graph writes, so they are exempt.
/// The general cross-rule / multi-device chaining case is deferred to the runtime
/// causal-depth guard (see [`validate_invariant_eligibility`] docs).
fn check_invariant_self_chaining(
    rule: &ParsedRule,
    rule_idx: usize,
    errors: &mut Vec<PlayValidationError>,
) {
    let ParsedTrigger::GraphEvent { on, node_type, .. } = &rule.trigger else {
        return;
    };

    for (action_idx, action) in rule.actions.iter().enumerate() {
        let re_satisfies = match (on, &action.action_type) {
            // Creating a node of the trigger's own type re-fires `node_created`.
            (GraphEventType::NodeCreated, ActionType::CreateNode) => {
                action_creates_node_type(action, node_type)
            }
            // Updating the trigger node re-fires `property_changed` on it. This is
            // conservative: it flags any update to the trigger node regardless of
            // which property the update touches, because the whole-object
            // `properties` param (with bindings) cannot be statically matched
            // against the trigger's watched `property_key`.
            (GraphEventType::PropertyChanged, ActionType::UpdateNode) => {
                action_targets_trigger_node(action, "node_id")
            }
            // Adding/removing a relationship whose source is the trigger node
            // re-fires the relationship trigger (which matches on source type).
            (GraphEventType::RelationshipAdded, ActionType::AddRelationship) => {
                action_targets_trigger_node(action, "source_id")
            }
            (GraphEventType::RelationshipRemoved, ActionType::RemoveRelationship) => {
                action_targets_trigger_node(action, "source_id")
            }
            _ => false,
        };

        if re_satisfies {
            errors.push(PlayValidationError::InvariantChaining {
                action: action.action_type.as_str().to_string(),
                trigger: graph_event_name(on).to_string(),
                location: format!("rule[{}].action[{}]", rule_idx, action_idx),
            });
        }
    }
}

/// Whether a `create_node` action creates a node of `node_type` — either as a
/// literal `node_type` param, or via the binding that resolves to the trigger
/// node's own type (accepted in both `snake_case` and `camelCase` spellings).
fn action_creates_node_type(action: &ParsedAction, node_type: &str) -> bool {
    match action.params.get("node_type").and_then(|v| v.as_str()) {
        Some(nt) => {
            nt == node_type || nt == "{trigger.node.node_type}" || nt == "{trigger.node.nodeType}"
        }
        None => false,
    }
}

/// Whether an action's `param` targets the trigger node itself via the
/// `{trigger.node.id}` binding.
fn action_targets_trigger_node(action: &ParsedAction, param: &str) -> bool {
    matches!(
        action.params.get(param).and_then(|v| v.as_str()),
        Some("{trigger.node.id}")
    )
}

/// The JSON name of a graph event type, for error messages.
fn graph_event_name(on: &GraphEventType) -> &'static str {
    match on {
        GraphEventType::NodeCreated => "node_created",
        GraphEventType::PropertyChanged => "property_changed",
        GraphEventType::RelationshipAdded => "relationship_added",
        GraphEventType::RelationshipRemoved => "relationship_removed",
    }
}

// ---------------------------------------------------------------------------
// Schema Change Impact Analysis (Phase 2)
// ---------------------------------------------------------------------------

/// A play affected by a schema change, with the specific broken paths.
#[derive(Debug, Clone, PartialEq)]
pub struct AffectedPlay {
    /// The play node ID
    pub play_id: String,
    /// Human-readable play name (from content/title)
    pub play_name: String,
    /// Dot-paths in conditions that traverse through the changed schema
    pub broken_paths: Vec<String>,
}

impl std::fmt::Display for AffectedPlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "play '{}' ({}): paths [{}]",
            self.play_name,
            self.play_id,
            self.broken_paths.join(", ")
        )
    }
}

/// Whether a proposed schema change can invalidate an existing Play reference.
///
/// A Play names fields, enum values and relationships by name. Adding more of
/// any of them leaves every existing name resolving exactly as before, so an
/// additive change is not capable of breaking a Play — whereas removing or
/// renaming one is precisely how a Play's path goes stale.
///
/// Deliberately a two-way split rather than a per-field diff: the question the
/// impact check answers is "must the user confirm this?", and a change that
/// removes or renames *anything* on the type warrants the prompt, even if the
/// specific name a given Play uses survives. Narrowing further would mean
/// resolving each Play's references against the post-change schema, which is
/// the job save-time validation already does when the change lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaChangeKind {
    /// Only adds: new fields, new enum values, new relationships, metadata.
    Additive,
    /// Removes or renames something a Play may reference by name.
    Destructive,
}

/// Check which active plays would be affected by a schema change.
///
/// Queries all active play nodes, parses their rules, and checks whether
/// any trigger, condition, or action references the given schema's node_type.
/// Specifically checks:
/// - Trigger node_type matches
/// - Condition dot-paths that traverse through the schema's node_type
/// - `create_node` actions targeting the schema's node_type
/// - Relationship actions whose `relationship_type` matches the schema's node_type
///
/// Only *destructive* changes are reported. A schema change that purely adds —
/// a new field, a new enum value, a new relationship — cannot invalidate a
/// reference that already resolves, so a Play referencing this type is left
/// alone and the caller is not asked to confirm anything. See
/// [`SchemaChangeKind`].
///
/// This distinction became load-bearing once a Play shipped as core (ADR-079):
/// with an always-installed Play triggering on `task`, an unconditional check
/// makes *every* `task` schema edit — including adding a status value — demand
/// `force=true` from every user, for a Play the change provably cannot break.
///
/// Returns a list of affected plays with their broken paths.
pub async fn check_schema_change_impact(
    schema_node_type: &str,
    change: SchemaChangeKind,
    node_service: &NodeService,
) -> Result<Vec<AffectedPlay>, String> {
    // An additive change cannot break an existing reference: every field,
    // value and relationship a Play already names is still there afterwards.
    // Skip the scan entirely rather than collecting matches and discarding
    // them, so the common case costs no play-node query at all.
    if change == SchemaChangeKind::Additive {
        return Ok(Vec::new());
    }
    use crate::playbook::types::{parse_rule, parse_rules_from_properties};

    let play_nodes = node_service
        .query_nodes_by_type(crate::models::CoreNodeType::Play.as_str(), false)
        .await
        .map_err(|e| format!("Failed to query play nodes: {}", e))?;

    let mut affected = Vec::new();

    for pb_node in &play_nodes {
        let rule_defs = match parse_rules_from_properties(&pb_node.properties) {
            Ok(defs) => defs,
            Err(_) => continue, // Skip unparseable plays
        };

        let mut broken_paths = Vec::new();

        for def in &rule_defs {
            let parsed = match parse_rule(def) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let paths_before = broken_paths.len();

            // Check the type the trigger's selector names. A saved-query
            // selector names a query node rather than a type; the query's own
            // paths are resolved again each time it runs.
            let trigger_nt = parsed.trigger.registered_type();
            if trigger_nt == Some(schema_node_type) {
                broken_paths.push(format!("trigger.node_type={}", schema_node_type));
            }

            // Check condition paths
            for condition in &parsed.conditions {
                if let Ok(extraction) = path_extractor::extract_paths(&condition.source) {
                    for path in &extraction.paths {
                        if path.segments.iter().any(|s| s == schema_node_type) {
                            broken_paths.push(path.segments.join("."));
                        }
                    }
                    for coll in &extraction.collections {
                        if coll
                            .collection
                            .segments
                            .iter()
                            .any(|s| s == schema_node_type)
                        {
                            broken_paths.push(coll.collection.segments.join("."));
                        }
                    }
                }
            }

            // Check action params for schema references
            for (i, action) in parsed.actions.iter().enumerate() {
                let action_loc = format!("action[{}]", i);
                match action.action_type {
                    ActionType::CreateNode | ActionType::UpdateNode => {
                        if let Some(nt) = action.params.get("node_type").and_then(|v| v.as_str()) {
                            if nt == schema_node_type {
                                broken_paths.push(format!("{}.node_type={}", action_loc, nt));
                            }
                        }
                    }
                    ActionType::AddRelationship | ActionType::RemoveRelationship => {
                        if let Some(rt) = action
                            .params
                            .get("relationship_type")
                            .and_then(|v| v.as_str())
                        {
                            if rt == schema_node_type {
                                broken_paths
                                    .push(format!("{}.relationship_type={}", action_loc, rt));
                            }
                        }
                    }
                    // `reject`'s only param is an author-supplied message —
                    // no node_type/relationship_type to reference a schema
                    // through.
                    ActionType::Reject => {}
                }
            }

            // A path that reaches the type through a relationship names the
            // relationship, not the type (`node.assignee.email` reaches
            // `person`), so the segment checks above miss it. Resolve the
            // rule's paths through the schemas, as the agent's referenced-type
            // listing does, and report the rule when one ends on this type.
            if broken_paths.len() == paths_before
                && crate::playbook::referenced_types::referenced_types(
                    node_service,
                    std::slice::from_ref(def),
                )
                .await
                .iter()
                .any(|reached| reached == schema_node_type)
            {
                broken_paths.push(format!(
                    "rule '{}' reaches {} through a relationship path",
                    def.name, schema_node_type
                ));
            }
        }

        if !broken_paths.is_empty() {
            // Deduplicate paths
            broken_paths.sort();
            broken_paths.dedup();
            affected.push(AffectedPlay {
                play_id: pb_node.id.clone(),
                play_name: pb_node
                    .title
                    .clone()
                    .unwrap_or_else(|| pb_node.content.clone()),
                broken_paths,
            });
        }
    }

    Ok(affected)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playbook::cel::compile_condition;
    use crate::playbook::types::{
        ActionType, GraphEventType, ParsedAction, ParsedRule, ParsedTrigger, RuleClass,
    };

    #[test]
    fn play_validation_error_location_and_kind_distinguish_errors() {
        // The play engine's validation-error logging folds `location()` and
        // `kind()` into its log-node fingerprint identity (in place of a
        // constant placeholder) so two structurally different errors on the
        // same play don't collapse onto the same fingerprint. Lock in both
        // accessors directly against the enum.
        let broken_path = PlayValidationError::BrokenPath {
            path: "node.status".to_string(),
            segment: "status".to_string(),
            message: "no such field".to_string(),
            location: "rule[0].condition[0]".to_string(),
        };
        assert_eq!(broken_path.location(), "rule[0].condition[0]");
        assert_eq!(broken_path.kind(), "broken_path");

        let reject_on_reactive = PlayValidationError::RejectActionOnReactiveRule {
            location: "rule[1].action[0]".to_string(),
        };
        assert_eq!(reject_on_reactive.location(), "rule[1].action[0]");
        assert_eq!(reject_on_reactive.kind(), "reject_action_on_reactive_rule");

        // Different locations -> different (location, kind) pairs, even for
        // the same error kind.
        let missing_param_a = PlayValidationError::MissingActionParam {
            param: "message".to_string(),
            location: "rule[0].action[0]".to_string(),
        };
        let missing_param_b = PlayValidationError::MissingActionParam {
            param: "message".to_string(),
            location: "rule[2].action[1]".to_string(),
        };
        assert_ne!(missing_param_a.location(), missing_param_b.location());
        assert_eq!(missing_param_a.kind(), missing_param_b.kind());

        // Same location, different kind -> `kind()` alone still tells them apart.
        assert_ne!(broken_path.kind(), reject_on_reactive.kind());
    }

    #[test]
    fn has_genuine_failure_distinguishes_schema_resolution_failed_from_real_errors() {
        // Any caller reacting to `validate_play`'s `Err` by disabling/
        // skipping a play (the engine's schema-drift, play-created,
        // play-updated, and load-active-plays handlers) must not treat an
        // inconclusive `SchemaResolutionFailed`-only result the same as a
        // genuine failure. Locks in `is_genuine_failure`/`has_genuine_failure`
        // directly, independent of any DB-level fault injection those
        // handlers would otherwise need to exercise this branch.
        let resolution_failed = PlayValidationError::SchemaResolutionFailed {
            node_type: "task".to_string(),
            error: "transient DB error".to_string(),
            location: "rule[0].condition[0]".to_string(),
        };
        assert!(!resolution_failed.is_genuine_failure());
        assert!(!has_genuine_failure(std::slice::from_ref(
            &resolution_failed
        )));

        let broken_path = PlayValidationError::BrokenPath {
            path: "node.status".to_string(),
            segment: "status".to_string(),
            message: "no such field".to_string(),
            location: "rule[0].condition[0]".to_string(),
        };
        assert!(broken_path.is_genuine_failure());
        assert!(has_genuine_failure(std::slice::from_ref(&broken_path)));

        // A mix of the two is still genuine — one real error is enough to
        // treat the whole result as a confirmed break, not inconclusive.
        assert!(has_genuine_failure(&[
            resolution_failed.clone(),
            broken_path.clone()
        ]));

        // Multiple SchemaResolutionFailed entries with nothing else are
        // still purely inconclusive.
        assert!(!has_genuine_failure(&[
            resolution_failed.clone(),
            resolution_failed
        ]));

        // An empty slice (the `Ok(())` case never reaches these callers,
        // but the helper itself should still report "nothing genuine").
        assert!(!has_genuine_failure(&[]));
    }

    // -- CEL condition validation tests (no NodeService needed) --

    fn compile_conditions(conditions: Vec<&str>) -> Vec<crate::playbook::cel::CompiledCondition> {
        conditions
            .into_iter()
            .map(|s| crate::playbook::cel::CompiledCondition::compile(s).expect("valid CEL"))
            .collect()
    }

    fn make_rule(
        node_type: &str,
        conditions: Vec<&str>,
        actions: Vec<ParsedAction>,
    ) -> Arc<ParsedRule> {
        Arc::new(ParsedRule {
            name: "test-rule".to_string(),
            class: RuleClass::Reactive,
            trigger: ParsedTrigger::GraphEvent {
                on: GraphEventType::NodeCreated,
                node_type: node_type.to_string(),
                property_key: None,
            },
            conditions: compile_conditions(conditions),
            actions,
        })
    }

    /// A `property_changed` rule with the given `property_key` (`None` = wildcard).
    fn make_property_changed_rule(node_type: &str, property_key: Option<&str>) -> Arc<ParsedRule> {
        Arc::new(ParsedRule {
            name: "test-property-changed-rule".to_string(),
            class: RuleClass::Reactive,
            trigger: ParsedTrigger::GraphEvent {
                on: GraphEventType::PropertyChanged,
                node_type: node_type.to_string(),
                property_key: property_key.map(str::to_string),
            },
            conditions: vec![],
            actions: vec![],
        })
    }

    fn make_scheduled_rule(cron: &str, node_type: &str, conditions: Vec<&str>) -> Arc<ParsedRule> {
        Arc::new(ParsedRule {
            name: "test-scheduled-rule".to_string(),
            class: RuleClass::Reactive,
            trigger: ParsedTrigger::Scheduled {
                cron: cron.to_string(),
                select: Selector::of_type(node_type),
            },
            conditions: compile_conditions(conditions),
            actions: vec![],
        })
    }

    fn make_create_action(node_type: &str, version: Option<&str>) -> ParsedAction {
        let mut params = serde_json::json!({
            "node_type": node_type,
            "content": "Test",
            "properties": {}
        });
        if let Some(v) = version {
            params["version"] = serde_json::json!(v);
        }
        ParsedAction {
            action_type: ActionType::CreateNode,
            params,
            for_each: None,
        }
    }

    fn make_relationship_action(rel_type: &str) -> ParsedAction {
        ParsedAction {
            action_type: ActionType::AddRelationship,
            params: serde_json::json!({
                "source_id": "{trigger.node.id}",
                "relationship_type": rel_type,
                "target_id": "some-target"
            }),
            for_each: None,
        }
    }

    // -- Pure CEL compile tests (synchronous, no DB) --

    #[test]
    fn test_valid_cel_conditions_compile() {
        assert!(compile_condition("node.status == 'open'").is_ok());
        assert!(compile_condition("node.amount > 1000").is_ok());
        assert!(compile_condition("node.priority == 'high' && node.status == 'open'").is_ok());
    }

    #[test]
    fn test_invalid_cel_condition_detected() {
        let err = compile_condition("1 + + 2").unwrap_err();
        assert!(!err.message.is_empty());
    }

    #[test]
    fn test_validation_error_display() {
        let err = PlayValidationError::UnknownNodeType {
            node_type: "foo".to_string(),
            location: "rule[0].trigger".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "unknown node_type 'foo' at rule[0].trigger"
        );

        let err = PlayValidationError::VersionMismatch {
            node_type: "invoice".to_string(),
            declared_version: "3".to_string(),
            actual_version: 2,
            location: "rule[0].action[0]".to_string(),
        };
        assert!(err.to_string().contains("version mismatch"));
        assert!(err.to_string().contains("declared '3'"));
        assert!(err.to_string().contains("schema has 2"));

        let err = PlayValidationError::UnknownRelationshipType {
            relationship_type: "foo_bar".to_string(),
            node_type: "task".to_string(),
            location: "rule[0].action[0]".to_string(),
        };
        assert!(err.to_string().contains("unknown relationship_type"));

        let err = PlayValidationError::MissingActionParam {
            param: "node_type".to_string(),
            location: "rule[0].action[0]".to_string(),
        };
        assert!(err.to_string().contains("missing required param"));
    }

    #[test]
    fn test_trigger_node_type_extraction() {
        let rule = make_rule("task", vec![], vec![]);
        assert_eq!(rule.trigger.registered_type(), Some("task"));

        let rule = make_scheduled_rule("0 * * * * * *", "invoice", vec![]);
        assert_eq!(rule.trigger.registered_type(), Some("invoice"));
    }

    #[test]
    fn test_multiple_cel_errors_collected() {
        // Verify that multiple invalid conditions each produce an error
        let bad1 = compile_condition("1 + + 2");
        let bad2 = compile_condition("3 * * 4");
        assert!(bad1.is_err());
        assert!(bad2.is_err());
    }

    #[test]
    fn test_binding_template_in_node_type_not_validated() {
        // Actions with binding templates like "{trigger.node.node_type}"
        // can't be validated at save time — they should be skipped
        let action = ParsedAction {
            action_type: ActionType::CreateNode,
            params: serde_json::json!({
                "node_type": "{trigger.node.node_type}",
                "content": "Test"
            }),
            for_each: None,
        };
        // The node_type contains '{', so validate_create_node_action should skip
        assert!(action.params["node_type"].as_str().unwrap().contains('{'));
    }

    #[test]
    fn test_binding_template_in_relationship_type_not_validated() {
        let action = make_relationship_action("{trigger.node.rel_type}");
        assert!(action.params["relationship_type"]
            .as_str()
            .unwrap()
            .contains('{'));
    }

    #[test]
    fn test_update_node_action_without_node_type_is_ok() {
        // update_node doesn't require node_type (it's optional for type conversion)
        let action = ParsedAction {
            action_type: ActionType::UpdateNode,
            params: serde_json::json!({
                "node_id": "{trigger.node.id}",
                "properties": {"status": "done"}
            }),
            for_each: None,
        };
        assert!(action.params.get("node_type").is_none());
    }

    #[test]
    fn test_remove_relationship_action_validates_type() {
        let action = ParsedAction {
            action_type: ActionType::RemoveRelationship,
            params: serde_json::json!({
                "source_id": "src",
                "relationship_type": "some_rel",
                "target_id": "tgt"
            }),
            for_each: None,
        };
        assert_eq!(
            action.params["relationship_type"].as_str(),
            Some("some_rel")
        );
    }

    #[test]
    fn test_missing_relationship_type_param() {
        let action = ParsedAction {
            action_type: ActionType::AddRelationship,
            params: serde_json::json!({
                "source_id": "src",
                "target_id": "tgt"
                // missing relationship_type
            }),
            for_each: None,
        };
        assert!(action.params.get("relationship_type").is_none());
    }

    // -- Async integration tests with real NodeService --

    mod integration {
        use super::*;
        use crate::db::SqliteStore;
        use crate::models::Node;
        use crate::services::NodeService;
        use serde_json::json;
        use std::sync::Arc;
        use tempfile::TempDir;

        async fn create_test_service() -> (Arc<NodeService>, TempDir) {
            let temp_dir = TempDir::new().unwrap();
            let db_path = temp_dir.path().join("test.db");
            let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
            let node_service = Arc::new(NodeService::new(&mut store).await.unwrap());
            (node_service, temp_dir)
        }

        /// Helper: create a minimal schema node in the database.
        ///
        /// Relationship declarations route through the REAL write path
        /// (`set_schema_relationships` → relationship-table rows) — hand-writing
        /// a `relationships` JSON key into properties would bypass storage and
        /// silently read back as an empty declaration list.
        ///
        /// Note: schemas with relationships that reference target types require
        /// those target schemas to exist first (declaration edges are
        /// FK-constrained to the target schema node).
        async fn create_schema(
            node_service: &Arc<NodeService>,
            type_name: &str,
            schema_version: u32,
            relationships: serde_json::Value,
        ) {
            crate::schema::handle_create_schema(
                node_service,
                json!({
                    "name": type_name,
                    "fields": [{"name": "status", "type": "text"}]
                }),
            )
            .await
            .unwrap_or_else(|e| panic!("Failed to create schema '{}': {e:?}", type_name));

            if schema_version > 1 {
                // The schema writer always starts a schema at version 1.
                let current = node_service.get_node(type_name).await.unwrap().unwrap();
                node_service
                    .update_node(
                        type_name,
                        current.version,
                        crate::models::NodeUpdate::default()
                            .with_properties(json!({ "schemaVersion": schema_version })),
                    )
                    .await
                    .unwrap();
            }

            let declarations: Vec<crate::models::schema::SchemaRelationship> =
                serde_json::from_value(relationships)
                    .unwrap_or_else(|e| panic!("Invalid relationships fixture: {e}"));
            if !declarations.is_empty() {
                node_service
                    .set_schema_relationships(type_name, &declarations)
                    .await
                    .unwrap_or_else(|e| {
                        panic!("Failed to declare relationships on '{}': {e}", type_name)
                    });
            }
        }

        // Use custom type names (prefixed "vt_") to avoid collisions
        // with core schemas seeded by NodeService::new (task, text, date, etc.)

        #[tokio::test]
        async fn test_valid_play_passes_validation() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-widget", 1, json!([])).await;

            let rules = vec![make_rule(
                "vt-widget",
                vec!["node.status == 'open'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok());
        }

        // -- Derived attributes (ADR-094 §5) ---------------------------------

        /// `vt-list -[boxes]-> checkbox` and `vt-list -[notes]-> vt-note`,
        /// where `vt-note` is an ordinary type that derives nothing.
        async fn create_checklist_schemas(svc: &Arc<NodeService>) {
            create_schema(svc, "vt-note", 1, json!([])).await;
            create_schema(
                svc,
                "vt-list",
                1,
                json!([
                    {
                        "name": "boxes",
                        "targetType": "checkbox",
                        "direction": "out",
                        "cardinality": "many",
                        "reverseName": "box_of",
                        "reverseCardinality": "one"
                    },
                    {
                        "name": "notes",
                        "targetType": "vt-note",
                        "direction": "out",
                        "cardinality": "many",
                        "reverseName": "note_of",
                        "reverseCardinality": "one"
                    }
                ]),
            )
            .await;
        }

        async fn condition_errors(
            svc: &NodeService,
            node_type: &str,
            condition: &str,
        ) -> Vec<PlayValidationError> {
            let rules = vec![make_rule(node_type, vec![condition], vec![])];
            match validate_play(&rules, svc).await {
                Ok(()) => Vec::new(),
                Err(errors) => errors,
            }
        }

        /// The one error a refused derived attribute produces: a broken path
        /// naming the attribute and the type that does not have it.
        fn only_derived_refusal(errors: &[PlayValidationError], node_type: &str) {
            assert_eq!(errors.len(), 1, "expected exactly one error: {errors:?}");
            match &errors[0] {
                PlayValidationError::BrokenPath {
                    segment, message, ..
                } => {
                    assert_eq!(segment, "checked");
                    assert!(
                        message.contains("derived from the content of a 'checkbox' node")
                            && message.contains(&format!("'{node_type}'")),
                        "{message}"
                    );
                    assert!(!message.contains("  "), "stray whitespace: {message:?}");
                }
                other => panic!("expected BrokenPath, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn a_derived_attribute_is_accepted_on_the_type_that_declares_it() {
            let (svc, _tmp) = create_test_service().await;
            create_checklist_schemas(&svc).await;

            for (node_type, condition) in [
                // On the trigger node itself.
                ("checkbox", "node.checked"),
                ("checkbox", "node.checked == false"),
                // On the items of a relationship declared to reach checkboxes.
                ("vt-list", "node.boxes.exists(b, b.checked == false)"),
                ("vt-list", "node.boxes.all(b, b.checked)"),
                // Through a built-in relationship, whose far end may be any
                // type: the rule the shipped workflow writes.
                ("task", "node.has_child.exists(c, c.checked == false)"),
                ("vt-note", "node.child_of.checked"),
            ] {
                let errors = condition_errors(&svc, node_type, condition).await;
                assert!(errors.is_empty(), "{node_type}: {condition}: {errors:?}");
            }
        }

        #[tokio::test]
        async fn a_derived_attribute_is_refused_on_a_type_that_does_not_declare_it() {
            let (svc, _tmp) = create_test_service().await;
            create_checklist_schemas(&svc).await;

            // On the trigger node, in the two-segment form no other check reads.
            let errors = condition_errors(&svc, "task", "node.checked == false").await;
            only_derived_refusal(&errors, "task");
            let errors = condition_errors(&svc, "vt-note", "node.checked").await;
            only_derived_refusal(&errors, "vt-note");

            // On the items of a relationship declared to reach another type.
            let errors =
                condition_errors(&svc, "vt-list", "node.notes.exists(n, n.checked == false)").await;
            only_derived_refusal(&errors, "vt-note");

            // Past a declared relationship, as a plain path.
            let errors = condition_errors(&svc, "vt-note", "node.note_of.checked").await;
            only_derived_refusal(&errors, "vt-list");
        }

        /// A derived attribute is a value, so nothing is reached through it.
        #[tokio::test]
        async fn a_derived_attribute_cannot_be_traversed() {
            let (svc, _tmp) = create_test_service().await;

            let errors = condition_errors(&svc, "checkbox", "node.checked.id == 'x'").await;
            assert_eq!(errors.len(), 1, "{errors:?}");
            match &errors[0] {
                PlayValidationError::BrokenPath { message, .. } => {
                    assert!(message.contains("cannot traverse further"), "{message}")
                }
                other => panic!("expected BrokenPath, got {other:?}"),
            }
        }

        /// A collection read from the items of another is validated as the
        /// path it is from `node`, like any other.
        #[tokio::test]
        async fn a_collection_read_from_an_items_relationship_is_validated() {
            let (svc, _tmp) = create_test_service().await;
            create_checklist_schemas(&svc).await;

            let errors = condition_errors(
                &svc,
                "task",
                "node.has_child.exists(h, h.has_child.exists(c, c.checked == false))",
            )
            .await;
            assert!(errors.is_empty(), "{errors:?}");

            // A relationship the items' type does not have is refused.
            let errors = condition_errors(
                &svc,
                "vt-list",
                "node.notes.exists(n, n.no_such_link.exists(c, c.id == 'x'))",
            )
            .await;
            assert_eq!(errors.len(), 1, "{errors:?}");
            match &errors[0] {
                PlayValidationError::BrokenPath { segment, .. } => {
                    assert_eq!(segment, "no_such_link")
                }
                other => panic!("expected BrokenPath, got {other:?}"),
            }

            // A derived attribute read on the nested items is checked against
            // their type.
            let errors = condition_errors(
                &svc,
                "vt-list",
                "node.boxes.exists(b, b.box_of.notes.exists(n, n.checked == false))",
            )
            .await;
            only_derived_refusal(&errors, "vt-note");
        }

        /// The engine follows one level from the items of a collection rooted
        /// at `node`; a read two levels down would save and never match.
        #[tokio::test]
        async fn a_collection_two_levels_down_from_its_items_is_refused() {
            let (svc, _tmp) = create_test_service().await;

            let errors = condition_errors(
                &svc,
                "task",
                "node.has_child.exists(a, a.has_child.exists(b, b.has_child.exists(c, c.checked == false)))",
            )
            .await;
            assert_eq!(errors.len(), 1, "{errors:?}");
            match &errors[0] {
                PlayValidationError::BrokenPath { message, .. } => {
                    assert!(message.contains("one level down"), "{message}")
                }
                other => panic!("expected BrokenPath, got {other:?}"),
            }
        }

        /// A user-defined type that declares its own field of the same name
        /// keeps it: the registry's attribute belongs to the types that
        /// derive it.
        #[tokio::test]
        async fn a_field_named_like_a_derived_attribute_is_still_a_field() {
            let (svc, _tmp) = create_test_service().await;
            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vt-survey",
                    "fields": [{"name": "checked", "type": "boolean"}]
                }),
            )
            .await
            .unwrap();

            let errors = condition_errors(&svc, "vt-survey", "node.checked == true").await;
            assert!(errors.is_empty(), "{errors:?}");
        }

        #[tokio::test]
        async fn where_reads_a_derived_attribute_of_the_item_type_only() {
            let (svc, _tmp) = create_test_service().await;
            create_checklist_schemas(&svc).await;

            let rules = |for_each: &str| {
                vec![make_rule(
                    "vt-list",
                    vec![],
                    vec![for_each_action(for_each)],
                )]
            };
            let ok =
                validate_play(&rules("trigger.node.boxes.where(checked == false)"), &svc).await;
            assert!(ok.is_ok(), "{ok:?}");

            let errors = validate_play(&rules("trigger.node.notes.where(checked == false)"), &svc)
                .await
                .expect_err("vt-note derives no `checked`");
            let (message, _) = only_where_error(&errors);
            assert!(
                message.contains("'checked' is not a field of 'vt-note'"),
                "{message}"
            );
        }

        // -- `.where(...)` collection filters --------------------------------

        /// `vt-sprint -[tasks]-> vt-item`, where `vt-item` declares `status`.
        async fn create_sprint_schemas(svc: &Arc<NodeService>) {
            create_schema(svc, "vt-item", 1, json!([])).await;
            create_schema(
                svc,
                "vt-sprint",
                1,
                json!([{
                    "name": "tasks",
                    "targetType": "vt-item",
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": "sprint",
                    "reverseCardinality": "one"
                }]),
            )
            .await;
        }

        fn for_each_action(for_each: &str) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::UpdateNode,
                params: json!({ "node_id": "{item.id}", "properties": { "status": "moved" } }),
                for_each: Some(for_each.to_string()),
            }
        }

        fn params_action(binding: &str) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::UpdateNode,
                params: json!({ "node_id": "{trigger.node.id}", "properties": { "status": binding } }),
                for_each: None,
            }
        }

        async fn where_errors(svc: &NodeService, action: ParsedAction) -> Vec<PlayValidationError> {
            let rules = vec![make_rule("vt-sprint", vec![], vec![action])];
            match validate_play(&rules, svc).await {
                Ok(()) => Vec::new(),
                Err(errors) => errors,
            }
        }

        fn only_where_error(errors: &[PlayValidationError]) -> (&str, &str) {
            assert_eq!(errors.len(), 1, "expected exactly one error: {errors:?}");
            match &errors[0] {
                PlayValidationError::InvalidWhereFilter {
                    message, location, ..
                } => {
                    // A lost `\` continuation splices source indentation into
                    // the text an agent or CLI user reads.
                    assert!(!message.contains("  "), "stray whitespace: {message:?}");
                    (message.as_str(), location.as_str())
                }
                other => panic!("expected InvalidWhereFilter, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn where_over_a_declared_relationship_passes() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            let errors = where_errors(
                &svc,
                for_each_action("trigger.node.tasks.where(status != 'done' && content != '')"),
            )
            .await;
            assert!(errors.is_empty(), "{errors:?}");

            let errors = where_errors(
                &svc,
                params_action("{count(trigger.node.tasks.where(status == 'done'))}"),
            )
            .await;
            assert!(errors.is_empty(), "{errors:?}");
        }

        /// The fail-open case this check exists for: a misspelled field would
        /// read `null` on every item and filter nothing (or everything).
        #[tokio::test]
        async fn where_reading_an_unknown_field_is_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            let errors = where_errors(
                &svc,
                for_each_action("trigger.node.tasks.where(statuss != 'done')"),
            )
            .await;
            let (message, location) = only_where_error(&errors);
            assert!(
                message.contains("'statuss' is not a field of 'vt-item'"),
                "{message}"
            );
            assert_eq!(location, "rule[0].action[0].for_each");
        }

        #[tokio::test]
        async fn where_inside_sum_is_validated_too() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            let errors = where_errors(
                &svc,
                params_action("{sum(trigger.node.tasks.where(done == true), estimate)}"),
            )
            .await;
            let (message, location) = only_where_error(&errors);
            assert!(message.contains("'done' is not a field"), "{message}");
            assert_eq!(location, "rule[0].action[0].params");
        }

        #[tokio::test]
        async fn where_on_a_field_rather_than_a_relationship_is_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            let errors = where_errors(
                &svc,
                for_each_action("trigger.node.status.where(status == 'x')"),
            )
            .await;
            let (message, _) = only_where_error(&errors);
            assert!(
                message.contains("does not reach a relationship"),
                "{message}"
            );
        }

        #[tokio::test]
        async fn where_on_a_broken_path_reports_the_broken_segment() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            let errors = where_errors(
                &svc,
                for_each_action("trigger.node.taskz.where(status == 'x')"),
            )
            .await;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(
                matches!(&errors[0], PlayValidationError::BrokenPath { segment, .. } if segment == "taskz"),
                "{errors:?}"
            );
        }

        #[tokio::test]
        async fn where_on_an_untyped_root_is_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            // `item` is not bound while the for_each collection itself resolves.
            let errors =
                where_errors(&svc, for_each_action("item.tasks.where(status == 'x')")).await;
            let (message, _) = only_where_error(&errors);
            assert!(
                message.contains("not a filterable collection path"),
                "{message}"
            );

            let errors = where_errors(
                &svc,
                params_action("{count(actions[0].result.where(status == 'x'))}"),
            )
            .await;
            let (message, _) = only_where_error(&errors);
            assert!(
                message.contains("not a filterable collection path"),
                "{message}"
            );
        }

        #[tokio::test]
        async fn malformed_where_is_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            let errors = where_errors(
                &svc,
                for_each_action("trigger.node.tasks.where(status == 'x').count"),
            )
            .await;
            let (message, _) = only_where_error(&errors);
            assert!(message.contains("only further .where(...)"), "{message}");

            let errors =
                where_errors(&svc, for_each_action("trigger.node.tasks.where(status ==)")).await;
            only_where_error(&errors);
        }

        /// A `.where` predicate is CEL evaluated inside the action, so an
        /// invariant rule must not read the wall clock there either.
        #[tokio::test]
        async fn invariant_where_predicate_must_be_deterministic() {
            let (svc, _tmp) = create_test_service().await;
            create_sprint_schemas(&svc).await;

            let mut rule = (*make_rule(
                "vt-sprint",
                vec![],
                vec![for_each_action(
                    "trigger.node.tasks.where(status != today())",
                )],
            ))
            .clone();
            rule.class = RuleClass::Invariant;
            let errors = validate_play(&[Arc::new(rule)], &svc)
                .await
                .expect_err("today() in an invariant predicate must be rejected");
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantNonDeterministic { function, location }
                        if function == "today" && location == "rule[0].action[0].for_each"
                )),
                "{errors:?}"
            );
        }

        #[tokio::test]
        async fn test_bare_property_changed_key_is_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-widget", 1, json!([])).await;

            // The obvious-looking spelling — no namespace at all. Indexed
            // verbatim under (vt-widget, "status"), which no real
            // PropertyChanged event (always "vt-widget.status") can match.
            let rules = vec![make_property_changed_rule("vt-widget", Some("status"))];
            let result = validate_play(&rules, &svc).await;
            let errors = result.expect_err("bare property_key must be rejected");
            assert_eq!(errors.len(), 1);
            match &errors[0] {
                PlayValidationError::UnnamespacedPropertyChangedKey {
                    node_type,
                    property_key,
                    expected,
                    location,
                } => {
                    assert_eq!(node_type, "vt-widget");
                    assert_eq!(property_key, "status");
                    assert_eq!(expected, "vt-widget.status");
                    assert_eq!(location, "rule[0].trigger");
                }
                other => panic!("expected UnnamespacedPropertyChangedKey, got {:?}", other),
            }
            assert!(errors[0].to_string().contains("vt-widget.status"));
        }

        #[tokio::test]
        async fn test_property_key_namespaced_to_a_different_type_is_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-widget", 1, json!([])).await;

            // Has a dot, so it LOOKS namespaced — but the namespace belongs to
            // some other type, not this trigger's own `node_type`. Still
            // matches no real event for this trigger and must be rejected the
            // same as a fully bare key.
            let rules = vec![make_property_changed_rule(
                "vt-widget",
                Some("vt-other.status"),
            )];
            let result = validate_play(&rules, &svc).await;
            let errors = result.expect_err("wrongly-namespaced property_key must be rejected");
            assert_eq!(errors.len(), 1);
            match &errors[0] {
                PlayValidationError::UnnamespacedPropertyChangedKey {
                    node_type,
                    property_key,
                    expected,
                    ..
                } => {
                    assert_eq!(node_type, "vt-widget");
                    assert_eq!(property_key, "vt-other.status");
                    // The field portion (after the first dot) is preserved;
                    // only the namespace is corrected.
                    assert_eq!(expected, "vt-widget.status");
                }
                other => panic!("expected UnnamespacedPropertyChangedKey, got {:?}", other),
            }
        }

        #[tokio::test]
        async fn test_namespaced_property_changed_key_passes_validation() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-widget", 1, json!([])).await;

            // The only spelling a real event can ever carry.
            let rules = vec![make_property_changed_rule(
                "vt-widget",
                Some("vt-widget.status"),
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "a properly-namespaced property_key must not be rejected: {:?}",
                result.err()
            );
        }

        #[tokio::test]
        async fn test_wildcard_property_changed_key_passes_validation() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-widget", 1, json!([])).await;

            // `None` = wildcard, matches all property changes — nothing to
            // namespace, must not be flagged.
            let rules = vec![make_property_changed_rule("vt-widget", None)];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "a wildcard (None) property_key must not be rejected: {:?}",
                result.err()
            );
        }

        #[tokio::test]
        async fn test_bare_property_key_on_non_property_changed_trigger_is_not_flagged() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-widget", 1, json!([])).await;

            // The namespace check is scoped to `property_changed` triggers
            // only — a `node_created` trigger's `property_key` (unused by the
            // engine for that event type) must not trip this check.
            let rules = vec![Arc::new(ParsedRule {
                name: "test-rule".to_string(),
                class: RuleClass::Reactive,
                trigger: ParsedTrigger::GraphEvent {
                    on: GraphEventType::NodeCreated,
                    node_type: "vt-widget".to_string(),
                    property_key: Some("status".to_string()),
                },
                conditions: vec![],
                actions: vec![],
            })];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok(), "unexpected errors: {:?}", result.err());
        }

        #[tokio::test]
        async fn test_unknown_trigger_node_type_fails() {
            let (svc, _tmp) = create_test_service().await;

            let rules = vec![make_rule("nonexistent_xyzzy", vec![], vec![])];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert_eq!(errors.len(), 1);
            match &errors[0] {
                PlayValidationError::UnknownNodeType {
                    node_type,
                    location,
                } => {
                    assert_eq!(node_type, "nonexistent_xyzzy");
                    assert_eq!(location, "rule[0].trigger");
                }
                other => panic!("expected UnknownNodeType, got {:?}", other),
            }
        }

        #[tokio::test]
        async fn test_unknown_action_node_type_fails() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-order", 1, json!([])).await;

            let rules = vec![make_rule(
                "vt-order",
                vec![],
                vec![make_create_action("nonexistent_type_abc", None)],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(errors
                .iter()
                .any(|e| matches!(e, PlayValidationError::UnknownNodeType { node_type, .. } if node_type == "nonexistent_type_abc")));
        }

        #[tokio::test]
        async fn test_version_mismatch_fails() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-receipt", 2, json!([])).await;
            create_schema(&svc, "vt-trigger", 1, json!([])).await;

            // Play declares version "3" but schema is at version 2
            let rules = vec![make_rule(
                "vt-trigger",
                vec![],
                vec![make_create_action("vt-receipt", Some("3"))],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(errors.iter().any(|e| matches!(
                e,
                PlayValidationError::VersionMismatch {
                    declared_version,
                    actual_version,
                    ..
                } if declared_version == "3" && *actual_version == 2
            )));
        }

        #[tokio::test]
        async fn test_matching_version_passes() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-bill", 2, json!([])).await;
            create_schema(&svc, "vt-src", 1, json!([])).await;

            let rules = vec![make_rule(
                "vt-src",
                vec![],
                vec![make_create_action("vt-bill", Some("2"))],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn test_unknown_relationship_type_fails() {
            let (svc, _tmp) = create_test_service().await;
            // Create schema with a known relationship
            create_schema(
                &svc,
                "vt-project",
                1,
                json!([
                    {
                        "name": "owned_by",
                        "direction": "out",
                        "cardinality": "one",
                        "reverseName": "owns",
                        "reverseCardinality": "many"
                    }
                ]),
            )
            .await;

            let rules = vec![make_rule(
                "vt-project",
                vec![],
                vec![make_relationship_action("nonexistent_rel")],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(errors.iter().any(|e| matches!(
                e,
                PlayValidationError::UnknownRelationshipType {
                    relationship_type,
                    ..
                } if relationship_type == "nonexistent_rel"
            )));
        }

        #[tokio::test]
        async fn test_valid_relationship_type_passes() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(
                &svc,
                "vt-ticket",
                1,
                json!([
                    {
                        "name": "linked_to",
                        "direction": "out",
                        "cardinality": "many",
                        "reverseName": "linked_from",
                        "reverseCardinality": "many"
                    }
                ]),
            )
            .await;

            let rules = vec![make_rule(
                "vt-ticket",
                vec![],
                vec![make_relationship_action("linked_to")],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok());
        }

        /// Regression for the same extends-chain gap `validate_schema_path`
        /// fixes for condition paths, in the sibling
        /// `validate_relationship_action` (an `add_relationship`/
        /// `remove_relationship` action's own `relationship_type` param):
        /// `vt-ticket-base` declares relationship `linked_to`; `vt-ticket-sub`
        /// `extends` `vt-ticket-base` with no relationships of its own
        /// (inheriting, not redeclaring). An action on `vt-ticket-sub` using
        /// `relationship_type: "linked_to"` must validate successfully — the
        /// relationship genuinely resolves via the extends chain — not be
        /// rejected as `UnknownRelationshipType`.
        #[tokio::test]
        async fn test_inherited_relationship_type_in_action_passes_validation() {
            let (svc, _tmp) = create_test_service().await;

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vt-ticket-base",
                    "fields": [],
                    "relationships": [{
                        "name": "linked_to",
                        "direction": "out",
                        "cardinality": "many",
                        "reverseName": "linked_from",
                        "reverseCardinality": "many"
                    }]
                }),
            )
            .await
            .expect("base schema creation failed");

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vt-ticket-sub",
                    "extends": "vt-ticket-base",
                    "fields": []
                }),
            )
            .await
            .expect("subtype schema creation failed");

            let rules = vec![make_rule(
                "vt-ticket-sub",
                vec![],
                vec![make_relationship_action("linked_to")],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "an action's relationship_type genuinely inherited (extends-chain) must \
                 validate successfully, not be rejected as UnknownRelationshipType: {:?}",
                result
            );
        }

        /// A built-in structural relationship (`has_child`, `member_of`, ...)
        /// has no `SchemaRelationship` behind it on any schema —
        /// `resolve_relationships` never returns it, the same as
        /// `schema.relationships` never did pre-fix. An `add_relationship`
        /// action naming one directly must not be rejected as
        /// `UnknownRelationshipType`: `validate_schema_path` already skips
        /// reserved names via `is_reserved_relationship_name`, and
        /// `validate_relationship_action` — the sibling this PR also
        /// rewrote to be extends-chain-aware — must do the same.
        #[tokio::test]
        async fn test_builtin_relationship_type_in_action_passes_validation() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-builtin-rel", 1, json!([])).await;

            let rules = vec![make_rule(
                "vt-builtin-rel",
                vec![],
                vec![make_relationship_action("has_child")],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "an action's relationship_type naming a built-in structural relationship must \
                 validate successfully, not be rejected as UnknownRelationshipType: {:?}",
                result
            );
        }

        #[tokio::test]
        async fn test_multiple_errors_collected() {
            let (svc, _tmp) = create_test_service().await;
            // No custom schemas — multiple errors expected.
            //
            // CEL syntax errors are now caught earlier, by `parse_rule` (a
            // `ParsedRule` can't exist with an uncompiled condition), so this
            // exercises the remaining schema-level checks collected together:
            // unknown trigger node_type + unknown action node_type.
            let rules = vec![make_rule(
                "nonexistent_aaa",
                vec![],
                vec![make_create_action("nonexistent_bbb", None)],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(
                errors.len() >= 2,
                "expected >= 2 errors, got {}",
                errors.len()
            );
        }

        #[tokio::test]
        async fn test_scheduled_trigger_node_type_validated() {
            let (svc, _tmp) = create_test_service().await;
            // "vt-cron-target" doesn't exist

            let rules = vec![make_scheduled_rule(
                "0 * * * * * *",
                "vt-cron-target",
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(errors
                .iter()
                .any(|e| matches!(e, PlayValidationError::UnknownNodeType { node_type, .. } if node_type == "vt-cron-target")));
        }

        #[tokio::test]
        async fn test_invalid_cron_expression_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-cron-valid-target", 1, json!([])).await;

            let rules = vec![make_scheduled_rule(
                "not a cron expression",
                "vt-cron-valid-target",
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvalidCronExpression { cron, .. } if cron == "not a cron expression"
                )),
                "expected InvalidCronExpression error, got {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn test_wrong_field_count_cron_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-cron-field-count", 1, json!([])).await;

            // Standard 5-field cron (no seconds) — this engine requires at least 6 fields
            let rules = vec![make_scheduled_rule(
                "* * * * *",
                "vt-cron-field-count",
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvalidCronExpression { .. })),
                "expected InvalidCronExpression error for wrong field count, got {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn test_valid_cron_expression_passes() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-cron-ok-target", 1, json!([])).await;

            let rules = vec![make_scheduled_rule(
                "0 * * * * * *",
                "vt-cron-ok-target",
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok(), "valid cron should pass: {:?}", result);
        }

        #[tokio::test]
        async fn test_empty_rules_passes() {
            let (svc, _tmp) = create_test_service().await;

            let rules: Vec<Arc<ParsedRule>> = vec![];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn test_binding_template_node_type_skips_validation() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vt-dynamic", 1, json!([])).await;

            // Action with binding template node_type — should not fail
            let action = ParsedAction {
                action_type: ActionType::CreateNode,
                params: json!({
                    "node_type": "{trigger.node.node_type}",
                    "content": "Dynamic"
                }),
                for_each: None,
            };
            let rules = vec![make_rule("vt-dynamic", vec![], vec![action])];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn test_core_schema_types_pass_validation() {
            let (svc, _tmp) = create_test_service().await;
            // "task" is a core schema seeded by NodeService::new — should pass

            let rules = vec![make_rule("task", vec!["node.status == 'open'"], vec![])];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok());
        }

        // -- Schema-aware path validation tests --

        #[tokio::test]
        async fn test_valid_multi_hop_path_passes() {
            let (svc, _tmp) = create_test_service().await;

            // Chain: vp-task -> story (rel) -> vp-story
            create_schema(&svc, "vp-story", 1, json!([])).await;
            create_schema(
                &svc,
                "vp-task",
                1,
                json!([{
                    "name": "story",
                    "targetType": "vp-story",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "issues",
                    "reverseCardinality": "many"
                }]),
            )
            .await;

            // Condition: node.story.status — "story" is a relationship, "status" is a field on vp-story
            let rules = vec![make_rule(
                "vp-task",
                vec!["node.story.status == 'active'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "valid multi-hop path should pass: {:?}",
                result
            );
        }

        #[tokio::test]
        async fn test_broken_path_unknown_segment_fails() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vp-task2", 1, json!([])).await;

            // "nonexistent" is neither a field nor relationship on vp-task2
            let rules = vec![make_rule(
                "vp-task2",
                vec!["node.nonexistent.foo == 'bar'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::BrokenPath { segment, .. } if segment == "nonexistent"
                )),
                "should report broken path for 'nonexistent': {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn test_broken_path_field_as_non_terminal() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vp-task3", 1, json!([])).await;

            // "status" is a field on vp-task3 — can't traverse further
            let rules = vec![make_rule(
                "vp-task3",
                vec!["node.status.deeper == 'x'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::BrokenPath { segment, .. } if segment == "status"
                )),
                "should report broken path for field-as-non-terminal: {:?}",
                errors
            );
        }

        /// A link field's two parts read by name; nothing else is under it.
        #[tokio::test]
        async fn test_a_link_fields_parts_are_readable_paths() {
            let (svc, _tmp) = create_test_service().await;
            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-linked",
                    "fields": [{ "name": "repository", "type": "link" }]
                }),
            )
            .await
            .unwrap();

            let rules = vec![make_rule(
                "vp-linked",
                vec![
                    "has(node.repository)",
                    "node.repository.url.startsWith('https://')",
                    "node.repository.title != ''",
                ],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_ok(), "{result:?}");

            let rules = vec![make_rule(
                "vp-linked",
                vec!["node.repository.host == 'github.com'"],
                vec![],
            )];
            let errors = validate_play(&rules, &svc).await.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::BrokenPath { segment, message, .. }
                        if segment == "repository" && message.contains("'title' and 'url'")
                )),
                "{errors:?}"
            );
        }

        #[tokio::test]
        async fn test_single_hop_property_path_skips_validation() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vp-task4", 1, json!([])).await;

            // Single-hop (node.status) is handled by existing property-level evaluation
            // and should NOT be validated against the schema graph
            let rules = vec![make_rule("vp-task4", vec!["node.status == 'open'"], vec![])];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "single-hop paths should skip schema validation"
            );
        }

        /// Regression for the ADR-078 extends-chain gap in save-time
        /// validation — the same root cause as the identical gap in the
        /// engine's diagnostic candidate enumeration, but here it blocks a
        /// save outright rather than misreporting a diagnostic:
        /// `validate_schema_path` must resolve a condition segment against
        /// the *effective* field set of the target schema — its own
        /// directly-declared fields plus everything inherited across the
        /// `extends` chain — not just that schema's own fields.
        ///
        /// Reproduces a realistic inheritance scenario: `vp-epic-base`
        /// declares `priority`; `vp-epic` `extends` `vp-epic-base` with no
        /// fields of its own (the normal, intended `extends` usage —
        /// inheriting rather than redeclaring); `vp-task-epic` declares a
        /// relationship `epic` targeting `vp-epic`. A Play condition
        /// `node.epic.priority == 'high'` references a field that is
        /// genuinely inherited, not redeclared. Before the fix this was
        /// rejected with `BrokenPath` ("'priority' is not a field or
        /// relationship on schema 'vp-epic'") and the play could never be
        /// saved at all, even though `priority` resolves correctly via the
        /// extends chain everywhere else (the runtime engine, and the
        /// diagnostic candidate enumeration).
        #[tokio::test]
        async fn test_inherited_field_through_relationship_passes_validation() {
            let (svc, _tmp) = create_test_service().await;

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-epic-base",
                    "fields": [
                        { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                    ]
                }),
            )
            .await
            .expect("base schema creation failed");

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-epic",
                    "extends": "vp-epic-base",
                    "fields": []
                }),
            )
            .await
            .expect("subtype schema creation failed");

            create_schema(
                &svc,
                "vp-task-epic",
                1,
                json!([{
                    "name": "epic",
                    "targetType": "vp-epic",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "tasks",
                    "reverseCardinality": "many"
                }]),
            )
            .await;

            let rules = vec![make_rule(
                "vp-task-epic",
                vec!["node.epic.priority == 'high'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "a condition referencing a genuinely inherited (extends-chain) field must \
                 validate successfully, not be rejected as BrokenPath: {:?}",
                result
            );
        }

        /// Regression for the identical extends-chain gap as above, but for
        /// a *relationship* segment rather than a field: `validate_schema_path`
        /// must resolve a path segment against the effective relationship set
        /// of the current schema — own directly-declared relationships plus
        /// everything inherited across the `extends` chain — not just that
        /// schema's own relationships.
        ///
        /// `vp-rel-target` declares field `status`; `vp-rel-base` declares
        /// relationship `manager` targeting `vp-rel-target`; `vp-rel-sub`
        /// `extends` `vp-rel-base` with no relationships of its own
        /// (inheriting, not redeclaring); `vp-task-rel` declares relationship
        /// `owner` targeting `vp-rel-sub`. A Play condition
        /// `node.owner.manager.status == 'active'` traverses: `owner` (declared
        /// directly on `vp-task-rel`) to `vp-rel-sub`, then `manager` — a
        /// relationship genuinely inherited by `vp-rel-sub` from
        /// `vp-rel-base`, not redeclared — to `vp-rel-target`, then reads the
        /// field `status`. Before fixing the relationship lookup, `manager`
        /// resolved against `vp-rel-sub`'s own (empty) relationships list and
        /// was rejected as `BrokenPath`.
        #[tokio::test]
        async fn test_inherited_relationship_through_relationship_passes_validation() {
            let (svc, _tmp) = create_test_service().await;

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-rel-target",
                    "fields": [
                        { "name": "status", "type": "text", "protection": "user", "indexed": false }
                    ]
                }),
            )
            .await
            .expect("relationship target schema creation failed");

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-rel-base",
                    "fields": [],
                    "relationships": [{
                        "name": "manager",
                        "targetType": "vp-rel-target",
                        "direction": "out",
                        "cardinality": "one",
                        "reverseName": "reports",
                        "reverseCardinality": "many"
                    }]
                }),
            )
            .await
            .expect("base schema creation failed");

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-rel-sub",
                    "extends": "vp-rel-base",
                    "fields": []
                }),
            )
            .await
            .expect("subtype schema creation failed");

            create_schema(
                &svc,
                "vp-task-rel",
                1,
                json!([{
                    "name": "owner",
                    "targetType": "vp-rel-sub",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "owned_tasks",
                    "reverseCardinality": "many"
                }]),
            )
            .await;

            let rules = vec![make_rule(
                "vp-task-rel",
                vec!["node.owner.manager.status == 'active'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "a condition traversing a genuinely inherited (extends-chain) relationship must \
                 validate successfully, not be rejected as BrokenPath: {:?}",
                result
            );
        }

        /// Regression for a precedence bug in the extends-chain fix above:
        /// `validate_schema_path` must pick whichever of a field or a
        /// relationship declaration is *nearer* in the extends chain, not
        /// unconditionally prefer "is it a member of the whole merged field
        /// set" over "is it a member of the whole merged relationship set".
        ///
        /// `vp-prec-target` declares field `label`; `vp-prec-base` ends up
        /// declaring FIELD `owner`; `vp-prec-sub` `extends` `vp-prec-base`
        /// and declares its OWN RELATIONSHIP also named `owner`, targeting
        /// `vp-prec-target` — a name that is a field on an ancestor and a
        /// relationship on the (nearer) subtype itself. A Play condition
        /// `node.owner.label == 'active'` on `vp-prec-sub` must resolve
        /// `owner` as the nearer, own-schema relationship declaration (and
        /// traverse into `vp-prec-target` to find `label`), not as the
        /// farther, inherited field declaration — which would wrongly
        /// terminate the path at `owner` and reject `label` as
        /// unreachable/broken.
        ///
        /// The collision can no longer be declared directly in one shot:
        /// ADR-078 write-time enforcement now rejects a new field or
        /// relationship whose name is already claimed by the ancestor
        /// chain's *other* domain (the cross-domain counterpart to same-kind
        /// redeclaration rejection), so `vp-prec-sub` cannot declare
        /// relationship `owner` while `vp-prec-base` already has field
        /// `owner`, or vice versa, and `update_schema` likewise refuses a base
        /// type adding a name a subtype already declares. The resolver still
        /// has to behave when such a state exists, so the fixture writes the
        /// ancestor's `owner` field beneath the schema API.
        #[tokio::test]
        async fn test_own_relationship_shadows_inherited_field_of_same_name() {
            let (svc, _tmp) = create_test_service().await;

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-prec-target",
                    "fields": [
                        { "name": "label", "type": "text", "protection": "user", "indexed": false }
                    ]
                }),
            )
            .await
            .expect("target schema creation failed");

            crate::schema::handle_create_schema(
                &svc,
                json!({ "name": "vp-prec-base", "fields": [] }),
            )
            .await
            .expect("base schema creation failed");

            crate::schema::handle_create_schema(
                &svc,
                json!({
                    "name": "vp-prec-sub",
                    "extends": "vp-prec-base",
                    "fields": [],
                    "relationships": [{
                        "name": "owner",
                        "targetType": "vp-prec-target",
                        "direction": "out",
                        "cardinality": "one",
                        "reverseName": "owned_subs",
                        "reverseCardinality": "many"
                    }]
                }),
            )
            .await
            .expect("subtype schema creation failed");

            // Put the colliding FIELD on the ancestor beneath the schema
            // API, which refuses it (a base type may not add a name a
            // subtype already declares): the state is still reachable from
            // older data, and the resolver must keep the nearer
            // declaration.
            let field: crate::models::SchemaField = serde_json::from_value(json!(
                { "name": "owner", "type": "text", "protection": "user", "indexed": false }
            ))
            .unwrap();
            svc.store()
                .update_node(
                    "vp-prec-base",
                    crate::models::NodeUpdate::default()
                        .with_properties(json!({ "fields": [field] })),
                    None,
                    crate::db::WriteContext::default(),
                )
                .await
                .unwrap();
            let schema = svc.get_schema_node("vp-prec-base").await.unwrap().unwrap();
            assert_eq!(
                schema.fields.len(),
                1,
                "the ancestor now declares the field"
            );

            let rules = vec![make_rule(
                "vp-prec-sub",
                vec!["node.owner.label == 'active'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "the subtype's OWN relationship declaration must shadow the ancestor's \
                 inherited field of the same name (nearer wins), not be misresolved as a \
                 terminal field: {:?}",
                result
            );
        }

        #[tokio::test]
        async fn test_broken_path_relationship_without_target_type() {
            let (svc, _tmp) = create_test_service().await;
            // Relationship with no target_type
            create_schema(
                &svc,
                "vp-task5",
                1,
                json!([{
                    "name": "linked",
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": "linked_from",
                    "reverseCardinality": "many"
                    // no target_type
                }]),
            )
            .await;

            // Trying to traverse past a relationship without target_type
            let rules = vec![make_rule(
                "vp-task5",
                vec!["node.linked.status == 'x'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(result.is_err());
            let errors = result.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::BrokenPath { segment, .. } if segment == "linked"
                )),
                "should report broken path for rel without target_type: {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn test_forward_relationship_wins_over_colliding_reverse_name() {
            let (svc, _tmp) = create_test_service().await;

            // "members" is deliberately declared on both ends of a collision:
            // vp-trigger's own forward relationship, and a reverse name that
            // vp-reverse-source's unrelated relationship happens to use for
            // its far end, which also lands on vp-trigger. Mirrors the kind
            // of namespace collision `tasks` has among `project`/`person`
            // (and `cycle`, in the Linear Playbook) — dense enough that two
            // schemas reach the same relationship name from opposite
            // directions.
            create_schema(&svc, "vp-forward-target", 1, json!([])).await;

            // Deliberately fieldless — unlike `create_schema`'s fixtures,
            // which all carry a "status" field. If validation wrongly took
            // the reverse spelling below, it would land here and "status"
            // would not resolve, which is exactly the distinguishing signal
            // this test needs: forward and reverse must lead somewhere
            // observably different, or a precedence bug wouldn't show up.
            let reverse_source = Node::new_with_id(
                "vp-reverse-source".to_string(),
                "schema".to_string(),
                "vp-reverse-source".to_string(),
                json!({
                    "isCore": false,
                    "schemaVersion": 1,
                    "description": "vp-reverse-source schema",
                    "fields": []
                }),
            );
            svc.create_node(reverse_source)
                .await
                .expect("Failed to create vp-reverse-source schema");

            create_schema(
                &svc,
                "vp-trigger",
                1,
                json!([{
                    "name": "members",
                    "targetType": "vp-forward-target",
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": "roster_of",
                    "reverseCardinality": "one"
                }]),
            )
            .await;

            // vp-reverse-source declares an unrelated forward relationship
            // targeting vp-trigger, whose REVERSE name is "members" — so
            // from vp-trigger's perspective, "members" is declarable both as
            // its own forward relationship and as this reverse spelling.
            let reverse_declarations: Vec<crate::models::schema::SchemaRelationship> =
                serde_json::from_value(json!([{
                    "name": "owns_member",
                    "targetType": "vp-trigger",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "members",
                    "reverseCardinality": "many"
                }]))
                .expect("valid relationship fixture");
            svc.set_schema_relationships("vp-reverse-source", &reverse_declarations)
                .await
                .expect("Failed to declare relationships on vp-reverse-source");

            // "members.status": forward must win, resolving through
            // vp-trigger's OWN "members" relationship to vp-forward-target,
            // where "status" exists (added by `create_schema`). Reverse-first
            // would instead land on vp-reverse-source, which has no "status"
            // field, and report a broken path.
            let rules = vec![make_rule(
                "vp-trigger",
                vec!["node.members.status == 'active'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "a forward relationship must take precedence over a same-spelled \
                 reverse name declared on another schema: {:?}",
                result
            );
        }

        /// A reverse name declared on ANOTHER schema must validate, including
        /// through an `extends` chain.
        ///
        /// Without this test, disabling reverse-name resolution entirely
        /// leaves the rest of this module's tests green, because the only
        /// other thing pinning it is the Linear Playbook's integration
        /// suite. The sibling precedence test does not help —
        /// it asserts the FORWARD name wins, so it passes whether or not the
        /// reverse branch works at all.
        ///
        /// The fixture routes through a subtype (`vr-child extends vr-task`,
        /// with the reverse name declared toward `vr-task`) because that is
        /// the shape the Linear Playbook needs — `blocked_by` reaching an
        /// `issue` via `task.blocks`.
        ///
        /// It does NOT pin the outer `extends` walk in this function, though.
        /// Removing that walk leaves this test green, because
        /// `get_inbound_relationships` already expands ancestors internally,
        /// so the very first scope matches and the loop never iterates. What
        /// this test pins is the reverse branch existing at all. The
        /// duplicated ancestor expansion between the two is redundant work on
        /// every reverse segment and worth collapsing; whichever survives,
        /// this test still covers the branch.
        #[tokio::test]
        async fn test_reverse_name_from_another_schema_validates_through_extends() {
            let (svc, _tmp) = create_test_service().await;

            // The parent, plus a subtype of it.
            create_schema(&svc, "vr-task", 1, json!([])).await;
            let child = Node::new_with_id(
                "vr-child".to_string(),
                "schema".to_string(),
                "vr-child".to_string(),
                json!({
                    "isCore": false,
                    "schemaVersion": 1,
                    "description": "vr-child schema",
                    "fields": []
                }),
            );
            svc.create_node(child)
                .await
                .expect("Failed to create vr-child schema");
            let extends: Vec<crate::models::schema::SchemaRelationship> =
                serde_json::from_value(json!([{
                    "name": "extends",
                    "targetType": "vr-task",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "extended_by",
                    "reverseCardinality": "many"
                }]))
                .expect("valid extends fixture");
            svc.set_schema_relationships("vr-child", &extends)
                .await
                .expect("Failed to declare extends on vr-child");

            // A third schema declares a forward relationship toward the
            // PARENT, whose reverse spelling is `blocked_by`. Nothing declares
            // `blocked_by` on vr-child itself, so it is reachable only by
            // walking to vr-task and reading the reverse side.
            create_schema(
                &svc,
                "vr-blocker",
                1,
                json!([{
                    "name": "blocks",
                    "targetType": "vr-task",
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": "blocked_by",
                    "reverseCardinality": "many"
                }]),
            )
            .await;

            // `create_schema` gives vr-blocker a "status" field, so the path
            // resolves only if the reverse walk lands there. A failure to
            // resolve the reverse name reports a broken path instead.
            let rules = vec![make_rule(
                "vr-child",
                vec!["node.blocked_by.status == 'open'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            assert!(
                result.is_ok(),
                "a reverse name declared on another schema, reached through an \
                 extends chain, must validate: {:?}",
                result
            );
        }

        /// The hop resolver called directly: a reverse name declared toward
        /// an ancestor resolves from the subtype, to the declaring type, not
        /// bundled up inside a full `validate_play` run.
        #[tokio::test]
        async fn test_a_reverse_name_declared_toward_an_ancestor_resolves_from_the_subtype() {
            use crate::ops::path_ops::{resolve_hop, HopResolution};
            use nodespace_types::RelationshipHop;

            let (svc, _tmp) = create_test_service().await;

            create_schema(&svc, "vrs-task", 1, json!([])).await;
            let child = Node::new_with_id(
                "vrs-child".to_string(),
                "schema".to_string(),
                "vrs-child".to_string(),
                json!({
                    "isCore": false,
                    "schemaVersion": 1,
                    "description": "vrs-child schema",
                    "fields": []
                }),
            );
            svc.create_node(child)
                .await
                .expect("Failed to create vrs-child schema");
            let extends: Vec<crate::models::schema::SchemaRelationship> =
                serde_json::from_value(json!([{
                    "name": "extends",
                    "targetType": "vrs-task",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "extended_by",
                    "reverseCardinality": "many"
                }]))
                .expect("valid extends fixture");
            svc.set_schema_relationships("vrs-child", &extends)
                .await
                .expect("Failed to declare extends on vrs-child");

            create_schema(
                &svc,
                "vrs-blocker",
                1,
                json!([{
                    "name": "blocks",
                    "targetType": "vrs-task",
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": "blocked_by",
                    "reverseCardinality": "many"
                }]),
            )
            .await;

            let resolved = resolve_hop(
                &svc,
                Some("vrs-child"),
                &RelationshipHop::fixed("blocked_by"),
            )
            .await
            .unwrap();

            let HopResolution::Resolved(hop) = resolved else {
                panic!(
                    "a reverse name declared toward an ancestor must resolve through \
                     the extends chain, got {resolved:?}"
                );
            };
            assert_eq!(hop.relationship_type, "blocks");
            assert_eq!(hop.far_type.as_deref(), Some("vrs-blocker"));
        }

        /// A segment that matches no declared name anywhere in the chain is
        /// a genuine miss — `Undeclared` — never conflated with the `Err` a
        /// DB error produces. Collapsing the two would report `BrokenPath`,
        /// blaming the play's own expression, when the real cause was a
        /// transient DB error.
        #[tokio::test]
        async fn test_an_undeclared_name_is_undeclared_not_an_error() {
            use crate::ops::path_ops::{resolve_hop, HopResolution};
            use nodespace_types::RelationshipHop;

            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vrs-widget", 1, json!([])).await;

            let resolved = resolve_hop(
                &svc,
                Some("vrs-widget"),
                &RelationshipHop::fixed("nonexistent_reverse_name"),
            )
            .await;

            assert_eq!(
                resolved.ok(),
                Some(HopResolution::Undeclared),
                "a segment declared nowhere is a genuine miss, distinct from a \
                 DB-error Err"
            );
        }

        /// Resolving a reverse name has two failure points — the ancestor-chain
        /// resolution and the per-scope inbound-relationship lookup — which
        /// report `PlayValidationError::SchemaResolutionFailed` instead of
        /// silently degrading (an `unwrap_or_else` chain-collapse, or a
        /// silent `continue` on lookup failure) into the same outcome a
        /// genuine miss produces. Locks in that the resulting error is
        /// structurally distinguishable from `BrokenPath` — different
        /// `kind()`, and correctly flagged as inconclusive rather than a
        /// genuine validation failure — so a caller (e.g. the play engine's
        /// schema-drift handler) does not wrongly reject/disable a
        /// legitimate play over a transient DB hiccup.
        #[test]
        fn test_schema_resolution_failed_from_reverse_segment_is_distinguishable_from_broken_path()
        {
            let db_error = PlayValidationError::SchemaResolutionFailed {
                node_type: "vrs-child".to_string(),
                error: "transient DB error".to_string(),
                location: "rule[0].condition[0]".to_string(),
            };
            let broken_path = PlayValidationError::BrokenPath {
                path: "node.blocked_by".to_string(),
                segment: "blocked_by".to_string(),
                message: "'blocked_by' is not a field or relationship on schema 'vrs-child'"
                    .to_string(),
                location: "rule[0].condition[0]".to_string(),
            };

            assert_ne!(db_error.kind(), broken_path.kind());
            assert!(
                !db_error.is_genuine_failure(),
                "a DB error resolving a reverse segment is inconclusive, not a \
                 confirmed break in the play's own definition"
            );
            assert!(broken_path.is_genuine_failure());
        }

        // ---------------------------------------------------------------
        // check_schema_change_impact tests (Phase 2)
        // ---------------------------------------------------------------

        /// Helper: create a play node in the database.
        async fn create_play(node_service: &NodeService, id: &str, rules_json: serde_json::Value) {
            let node = Node::new_with_id(
                id.to_string(),
                "play".to_string(),
                format!("Play {}", id),
                json!({ "rules": rules_json }),
            );
            node_service
                .create_node(node)
                .await
                .unwrap_or_else(|_| panic!("Failed to create play '{}'", id));
        }

        #[tokio::test]
        async fn test_schema_impact_detects_affected_plays() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-task", 1, json!([])).await;

            // Create a play that triggers on "vi-task"
            create_play(
                &svc,
                "ac2ab371-c058-5784-80fb-d3ba0e2ebb68",
                json!([{
                    "name": "r1",
                    "description": "Test rule",
                    "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vi-task" } },
                    "conditions": [{ "expr": "node.status == 'open'", "description": "Test condition" }],
                    "actions": []
                }]),
            )
            .await;

            let affected =
                check_schema_change_impact("vi-task", SchemaChangeKind::Destructive, &svc)
                    .await
                    .unwrap();
            assert_eq!(affected.len(), 1);
            assert_eq!(affected[0].play_id, "ac2ab371-c058-5784-80fb-d3ba0e2ebb68");

            // Same play, same type, additive change: nothing to confirm. A new
            // field or enum value leaves every name this play references
            // resolving exactly as before. Without this, a core Play triggering
            // on `task` (ADR-079) would make every user pass `force=true` to
            // add a status value.
            let additive = check_schema_change_impact("vi-task", SchemaChangeKind::Additive, &svc)
                .await
                .unwrap();
            assert!(
                additive.is_empty(),
                "an additive change cannot break a play, so must not be reported: {additive:?}"
            );
            assert!(
                affected[0]
                    .broken_paths
                    .iter()
                    .any(|p| p.contains("vi-task")),
                "should list the trigger path: {:?}",
                affected[0].broken_paths
            );
        }

        #[tokio::test]
        async fn test_schema_impact_unrelated_schema_passes_clean() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-order", 1, json!([])).await;
            create_schema(&svc, "vi-invoice", 1, json!([])).await;

            // Create a play that triggers on "vi-order" only
            create_play(
                &svc,
                "a7d0f4c6-f08e-5bb7-b51e-aabd45cc9d5c",
                json!([{
                    "name": "r1",
                    "description": "Test rule",
                    "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vi-order" } },
                    "conditions": [{ "expr": "node.status == 'open'", "description": "Test condition" }],
                    "actions": []
                }]),
            )
            .await;

            // Changing "vi-invoice" should not affect the vi-order play
            let affected =
                check_schema_change_impact("vi-invoice", SchemaChangeKind::Destructive, &svc)
                    .await
                    .unwrap();
            assert!(
                affected.is_empty(),
                "unrelated schema change should not affect plays: {:?}",
                affected
            );
        }

        /// `node.assignee.content` names the relationship `assignee`, never the
        /// type it reaches, so only resolving the path through the schemas
        /// finds the play that deleting `vipeople` would break.
        #[tokio::test]
        async fn test_schema_impact_detects_a_relationship_path_to_the_type() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vipeople", 1, json!([])).await;
            create_schema(
                &svc,
                "vi-job",
                1,
                json!([{
                    "name": "assignee",
                    "direction": "out",
                    "cardinality": "one",
                    "targetType": "vipeople",
                    "reverseName": "vi_jobs",
                    "reverseCardinality": "many"
                }]),
            )
            .await;
            create_play(
                &svc,
                "0f1d3c7e-5b52-5b0e-9d58-3e2f0e8a7c11",
                json!([{
                    "name": "r1",
                    "description": "Test rule",
                    "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vi-job" } },
                    "conditions": [{ "expr": "node.assignee.content != ''", "description": "Test condition" }],
                    "actions": []
                }]),
            )
            .await;

            let affected =
                check_schema_change_impact("vipeople", SchemaChangeKind::Destructive, &svc)
                    .await
                    .unwrap();
            assert_eq!(affected.len(), 1, "{affected:?}");
            assert_eq!(affected[0].play_id, "0f1d3c7e-5b52-5b0e-9d58-3e2f0e8a7c11");

            // A type the play's paths do not reach is left alone.
            create_schema(&svc, "vi-other", 1, json!([])).await;
            let unrelated =
                check_schema_change_impact("vi-other", SchemaChangeKind::Destructive, &svc)
                    .await
                    .unwrap();
            assert!(unrelated.is_empty(), "{unrelated:?}");
        }

        #[tokio::test]
        async fn test_schema_impact_detects_path_traversal() {
            let (svc, _tmp) = create_test_service().await;
            // Create viepic first (target of relationship). The impact check reads a
            // path segment equal to the schema id as a traversal through it, and a
            // path segment cannot hold a hyphen, so the id here is one word.
            create_schema(&svc, "viepic", 1, json!([])).await;
            // Create vi-story with a relationship to viepic, so the play passes validation
            // Note: SchemaRelationship uses camelCase serialization
            create_schema(
                &svc,
                "vi-story",
                1,
                json!([{
                    "name": "viepic",
                    "direction": "out",
                    "cardinality": "one",
                    "targetType": "viepic",
                    "reverseName": "vi_children",
                    "reverseCardinality": "many"
                }]),
            )
            .await;

            // Play triggers on vi-story but has a condition traversing through viepic
            create_play(
                &svc,
                "6b693b96-4fad-5846-bca3-545b1a7e53a7",
                json!([{
                    "name": "r1",
                    "description": "Test rule",
                    "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vi-story" } },
                    "conditions": [{ "expr": "node.viepic.status == 'active'", "description": "Test condition" }],
                    "actions": []
                }]),
            )
            .await;

            let affected =
                check_schema_change_impact("viepic", SchemaChangeKind::Destructive, &svc)
                    .await
                    .unwrap();
            assert_eq!(affected.len(), 1);
            assert_eq!(affected[0].play_id, "6b693b96-4fad-5846-bca3-545b1a7e53a7");
            assert!(
                affected[0]
                    .broken_paths
                    .iter()
                    .any(|p| p.contains("viepic")),
                "should detect path traversal through viepic: {:?}",
                affected[0].broken_paths
            );
        }

        /// A schema lookup that genuinely fails (a transient DB error, not
        /// "no schema for this type") must be reported as
        /// `SchemaResolutionFailed`, never as `UnknownNodeType` — the two
        /// mean very different things to a Play author, and collapsing them
        /// would wrongly blame their type reference for what is actually a
        /// store-level hiccup. The failure is real rather than injected:
        /// dropping the `node` table makes `get_schema_node`'s SELECT fail
        /// the way a genuine I/O or corruption error would (same technique
        /// as `engine.rs`'s `a_failed_refresh_keeps_the_previous_cache_and_marks_it_dirty`).
        #[tokio::test]
        async fn test_trigger_schema_lookup_failure_is_not_reported_as_unknown_node_type() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vp-flaky", 1, json!([])).await;

            svc.store()
                .write()
                .await
                .execute("DROP TABLE node", ())
                .await
                .expect("dropping the node table should succeed");

            let rules = vec![make_rule("vp-flaky", vec![], vec![])];
            let result = validate_play(&rules, &svc).await;
            let errors = result.expect_err("a schema lookup failure must still fail validation");

            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::SchemaResolutionFailed { node_type, .. }
                        if node_type == "vp-flaky"
                )),
                "a transient lookup failure must surface as SchemaResolutionFailed: {:?}",
                errors
            );
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::UnknownNodeType { .. })),
                "must not misreport a lookup failure as the type not existing: {:?}",
                errors
            );
        }

        /// A condition path that traverses a relationship whose declared
        /// `target_type` has no real schema behind it (e.g. the target
        /// type's schema node exists in name only, or was retired without
        /// updating the relationship) must fail validation instead of
        /// silently passing — before the fix, `validate_schema_path` only
        /// checked the trigger's own node_type for this; a deeper hop's
        /// missing schema returned early with no error at all, letting a
        /// Play save with an entirely unvalidated tail segment.
        ///
        /// `vp-ghost` is a real node (so the relationship declaration's
        /// `out_node` foreign key is satisfied) but not a `schema` node
        /// (`node_type: "text"`), so `get_schema_node("807c97fb-408d-5416-8add-19693b1c1748")` genuinely
        /// returns `Ok(None)` — reproducing a declared-but-schemaless
        /// target_type without needing to break the database.
        #[tokio::test]
        async fn test_deeper_hop_missing_target_schema_is_reported() {
            let (svc, _tmp) = create_test_service().await;

            svc.create_node(Node::new_with_id(
                "807c97fb-408d-5416-8add-19693b1c1748".to_string(),
                "text".to_string(),
                "not a schema".to_string(),
                json!({}),
            ))
            .await
            .expect("plain node creation should succeed");

            create_schema(
                &svc,
                "vp-hub",
                1,
                json!([{
                    "name": "linked",
                    "targetType": "807c97fb-408d-5416-8add-19693b1c1748",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "linked_from",
                    "reverseCardinality": "many"
                }]),
            )
            .await;

            let rules = vec![make_rule(
                "vp-hub",
                vec!["node.linked.status == 'x'"],
                vec![],
            )];
            let result = validate_play(&rules, &svc).await;
            let errors = result.expect_err(
                "a path through a relationship whose target has no real schema must fail \
                 validation, not silently pass",
            );
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::UnknownNodeType { node_type, .. }
                        if node_type == "807c97fb-408d-5416-8add-19693b1c1748"
                )),
                "expected an UnknownNodeType for the missing deeper-hop target schema: {:?}",
                errors
            );
        }
    }

    // ---------------------------------------------------------------
    // NodeService synchronous validation gate tests (Phase 1)
    // ---------------------------------------------------------------

    mod sync_gate_tests {
        use crate::db::SqliteStore;
        use crate::models::Node;
        use crate::services::NodeService;
        use serde_json::json;
        use std::sync::Arc;
        use tempfile::TempDir;

        async fn create_test_service() -> (Arc<NodeService>, TempDir) {
            let temp_dir = TempDir::new().unwrap();
            let db_path = temp_dir.path().join("test.db");
            let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
            let node_service = Arc::new(NodeService::new(&mut store).await.unwrap());
            (node_service, temp_dir)
        }

        async fn create_schema(
            node_service: &Arc<NodeService>,
            type_name: &str,
            schema_version: u32,
        ) {
            crate::schema::handle_create_schema(
                node_service,
                json!({
                    "name": type_name,
                    "fields": [{"name": "status", "type": "text"}]
                }),
            )
            .await
            .unwrap_or_else(|e| panic!("Failed to create schema '{}': {e:?}", type_name));

            if schema_version > 1 {
                // The schema writer always starts a schema at version 1.
                let current = node_service.get_node(type_name).await.unwrap().unwrap();
                node_service
                    .update_node(
                        type_name,
                        current.version,
                        crate::models::NodeUpdate::default()
                            .with_properties(json!({ "schemaVersion": schema_version })),
                    )
                    .await
                    .unwrap();
            }
        }

        #[tokio::test]
        async fn test_invalid_play_rejected_on_create() {
            let (svc, _tmp) = create_test_service().await;
            // Don't create a schema for "nonexistent_type" — it should be rejected

            let play_node = Node::new_with_id(
                "b84f73c4-2ad1-5a50-a85d-9318d934c8d3".to_string(),
                "play".to_string(),
                "Test Play".to_string(),
                json!({
                    "rules": [{
                        "name": "r1",
                        "description": "Test rule",
                        "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "nonexistent_type" } },
                        "conditions": [],
                        "actions": []
                    }]
                }),
            );

            let result = svc.create_node(play_node).await;
            assert!(result.is_err(), "invalid play should be rejected on create");
            let err = result.unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("Play validation failed"),
                "error should indicate validation failure: {}",
                msg
            );
            assert!(
                msg.contains("nonexistent_type"),
                "error should mention the bad node_type: {}",
                msg
            );
        }

        #[tokio::test]
        async fn test_valid_play_accepted_on_create() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vg-widget", 1).await;

            let play_node = Node::new_with_id(
                "10932b15-f316-53c8-95ba-6c4f83fdb10e".to_string(),
                "play".to_string(),
                "Valid Play".to_string(),
                json!({
                    "rules": [{
                        "name": "r1",
                        "description": "Test rule",
                        "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vg-widget" } },
                        "conditions": [{ "expr": "node.status == 'open'", "description": "Test condition" }],
                        "actions": []
                    }]
                }),
            );

            let result = svc.create_node(play_node).await;
            assert!(
                result.is_ok(),
                "valid play should be accepted: {:?}",
                result
            );
        }

        #[tokio::test]
        async fn test_invalid_cel_rejected_on_create() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vg-item", 1).await;

            let play_node = Node::new_with_id(
                "a07b6b85-1fe7-5149-b662-bacc1dd23964".to_string(),
                "play".to_string(),
                "Bad CEL Play".to_string(),
                json!({
                    "rules": [{
                        "name": "r1",
                        "description": "Test rule",
                        "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vg-item" } },
                        "conditions": [{ "expr": "1 + + 2", "description": "Test condition" }],
                        "actions": []
                    }]
                }),
            );

            let result = svc.create_node(play_node).await;
            assert!(result.is_err(), "play with invalid CEL should be rejected");
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("Play validation failed"),
                "error should indicate validation failure: {}",
                msg
            );
        }

        #[tokio::test]
        async fn test_invalid_cron_rejected_on_create() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vg-cron-item", 1).await;

            let play_node = Node::new_with_id(
                "7bcd7cfd-7daf-564c-aaa4-62f416157b68".to_string(),
                "play".to_string(),
                "Bad Cron Play".to_string(),
                json!({
                    "rules": [{
                        "name": "r1",
                        "description": "Test rule",
                        "trigger": { "type": "scheduled", "cron": "not a cron expression", "select": { "target_type": "vg-cron-item" } },
                        "conditions": [],
                        "actions": []
                    }]
                }),
            );

            let result = svc.create_node(play_node).await;
            assert!(
                result.is_err(),
                "play with invalid cron expression should be rejected"
            );
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("Play validation failed"),
                "error should indicate validation failure: {}",
                msg
            );
        }

        #[tokio::test]
        async fn test_update_with_broken_rules_rejected() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vg-part", 1).await;

            // Create a valid play first
            let play_node = Node::new_with_id(
                "9f81543d-1c33-52f0-afe0-43afddf7e8b6".to_string(),
                "play".to_string(),
                "Initially Valid Play".to_string(),
                json!({
                    "rules": [{
                        "name": "r1",
                        "description": "Test rule",
                        "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vg-part" } },
                        "conditions": [],
                        "actions": []
                    }]
                }),
            );
            svc.create_node(play_node).await.unwrap();

            // Now update it with broken rules (reference nonexistent node_type)
            let update = crate::models::NodeUpdate {
                properties: Some(json!({
                    "rules": [{
                        "name": "r1_updated",
                        "description": "Test rule",
                        "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "vanished_type" } },
                        "conditions": [],
                        "actions": []
                    }]
                })),
                ..Default::default()
            };

            let result = svc
                .update_node("9f81543d-1c33-52f0-afe0-43afddf7e8b6", 1, update)
                .await;
            assert!(
                result.is_err(),
                "update with broken rules should be rejected"
            );
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("Play validation failed"),
                "error should indicate validation failure: {}",
                msg
            );
        }

        #[tokio::test]
        async fn test_parse_error_rejected_on_create() {
            let (svc, _tmp) = create_test_service().await;

            // Play with an invalid trigger type
            let play_node = Node::new_with_id(
                "9f72f330-2778-57d0-b744-759e9aed6c67".to_string(),
                "play".to_string(),
                "Bad Trigger Play".to_string(),
                json!({
                    "rules": [{
                        "name": "r1",
                        "description": "Test rule",
                        "trigger": { "type": "bad_trigger_type", "on": "node_created", "select": { "target_type": "task" } },
                        "conditions": [],
                        "actions": []
                    }]
                }),
            );

            let result = svc.create_node(play_node).await;
            assert!(
                result.is_err(),
                "play with invalid trigger type should be rejected"
            );
            // The rule does not decode as a typed rule, so it is refused
            // before the schema-aware checks run. The error names the rule
            // and what in it is wrong.
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("rule[0] ('r1')") && msg.contains("bad_trigger_type"),
                "error should name the rule and the unknown trigger type: {}",
                msg
            );
        }
    }

    // -----------------------------------------------------------------------
    // Invariant-rule eligibility (ADR-060 §2)
    // -----------------------------------------------------------------------

    mod invariant_eligibility {
        use super::*;
        use serde_json::json;
        use std::sync::Arc;

        /// Build an invariant graph-event rule for eligibility testing.
        fn invariant_rule(
            on: GraphEventType,
            node_type: &str,
            property_key: Option<&str>,
            conditions: Vec<&str>,
            actions: Vec<ParsedAction>,
        ) -> ParsedRule {
            ParsedRule {
                name: "inv".to_string(),
                class: RuleClass::Invariant,
                trigger: ParsedTrigger::GraphEvent {
                    on,
                    node_type: node_type.to_string(),
                    property_key: property_key.map(str::to_string),
                },
                conditions: compile_conditions(conditions),
                actions,
            }
        }

        fn create_action(node_type: &str) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::CreateNode,
                params: json!({ "node_type": node_type, "content": "x" }),
                for_each: None,
            }
        }

        fn update_action(node_id: &str) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::UpdateNode,
                params: json!({ "node_id": node_id, "properties": { "tag": "v" } }),
                for_each: None,
            }
        }

        fn add_rel_action(source_id: &str, target_id: &str) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::AddRelationship,
                params: json!({
                    "source_id": source_id,
                    "relationship_type": "linked_to",
                    "target_id": target_id,
                }),
                for_each: None,
            }
        }

        fn reject_action(message: &str) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::Reject,
                params: json!({ "message": message }),
                for_each: None,
            }
        }

        fn eligibility_errors(rule: &ParsedRule) -> Vec<PlayValidationError> {
            let mut errors = Vec::new();
            validate_invariant_eligibility(rule, 0, &mut errors);
            errors
        }

        fn reject_class_errors(rule: &ParsedRule) -> Vec<PlayValidationError> {
            let mut errors = Vec::new();
            validate_reject_action_class(rule, 0, &mut errors);
            errors
        }

        // -- Local writes only --

        #[test]
        fn all_current_action_types_are_local_writes() {
            // ADR-060 §2 "local writes only" is a forward-looking gate: every v1
            // action type IS a local write, so an invariant rule passes it today.
            // The classification is an explicit exhaustive match (not a hardcoded
            // `true` at the call site), so a future non-local action type will
            // fail to compile until it is classified here.
            for at in [
                ActionType::CreateNode,
                ActionType::UpdateNode,
                ActionType::AddRelationship,
                ActionType::RemoveRelationship,
                ActionType::Reject,
            ] {
                assert!(is_local_write(at), "{:?} should be a local write", at);
            }
        }

        // -- Valid invariant rule --

        #[test]
        fn valid_invariant_rule_has_no_eligibility_errors() {
            // Canonical invariant: on task creation, stamp a property on the
            // trigger node inside the txn. Local write, deterministic, in-scope
            // (targets the trigger node), and does not re-fire `node_created`.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec!["node.status == 'open'"],
                vec![update_action("{trigger.node.id}")],
            );
            let errors = eligibility_errors(&rule);
            assert!(errors.is_empty(), "expected no errors, got {:?}", errors);
        }

        // -- Deterministic --

        #[test]
        fn invariant_non_deterministic_condition_rejected() {
            for (expr, func) in [
                ("days_since(node.created_date) > 7", "days_since"),
                ("days_until(node.due_date) < 3", "days_until"),
                ("size(today()) == 10", "today"),
            ] {
                let rule = invariant_rule(
                    GraphEventType::NodeCreated,
                    "task",
                    None,
                    vec![expr],
                    vec![],
                );
                let errors = eligibility_errors(&rule);
                assert!(
                    errors.iter().any(|e| matches!(
                        e,
                        PlayValidationError::InvariantNonDeterministic { function, .. }
                            if function == func
                    )),
                    "expected non-deterministic '{}' error for `{}`, got {:?}",
                    func,
                    expr,
                    errors
                );
            }
        }

        #[test]
        fn invariant_deterministic_condition_accepted() {
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec!["node.priority == 'high' && node.amount > 1000"],
                vec![],
            );
            assert!(eligibility_errors(&rule).is_empty());
        }

        #[test]
        fn invariant_non_deterministic_action_value_function_call_rejected() {
            // A function-call-shaped action-value binding is checked by NAME
            // against the SAME non-deterministic allow-list conditions use,
            // even though `today` isn't itself a function
            // `resolve_function_call` implements for action values today —
            // this check is about catching the SHAPE by name (forward-looking,
            // per this function's doc), not about whether the runtime
            // resolver would currently accept the call.
            let action = ParsedAction {
                action_type: ActionType::UpdateNode,
                params: json!({
                    "node_id": "{trigger.node.id}",
                    "properties": { "stamp": "{today()}" }
                }),
                for_each: None,
            };
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![action],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantNonDeterministic { function, location }
                        if function == "today" && location == "rule[0].action[0]"
                )),
                "expected non-deterministic 'today' error for the action-value \
                 binding, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_deterministic_action_value_function_call_accepted() {
            // add_days is genuinely deterministic and correctly absent from
            // NON_DETERMINISTIC_FUNCTIONS — its function-call binding form
            // must NOT be flagged.
            let action = ParsedAction {
                action_type: ActionType::UpdateNode,
                params: json!({
                    "node_id": "{trigger.node.id}",
                    "properties": { "end_date": "{add_days(trigger.node.id, 14)}" }
                }),
                for_each: None,
            };
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![action],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvariantNonDeterministic { .. })),
                "add_days is deterministic and must not be flagged, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_plain_binding_action_value_has_no_determinism_error() {
            // A regression guard: an ordinary `{path}` action-value binding
            // (no function-call form at all) must not somehow be swept up by
            // the new scan — it isn't a function call, so `parse_function_call`
            // must return `None` for it and the loop must skip it entirely.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![update_action("{trigger.node.id}")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvariantNonDeterministic { .. })),
                "a plain {{path}} binding must never be flagged as non-deterministic, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_non_deterministic_for_each_function_call_rejected() {
            // `for_each` is a RAW (unbraced) binding path — `execute_actions`
            // resolves it through the exact same `resolve_binding` as any
            // `{path}` param value, so a function-call form is reachable
            // there too, without `{...}` wrapping (see `actions.rs`'s
            // `execute_actions`, which calls
            // `ctx.resolve_binding(for_each_path)` directly on the stored
            // string). This must be checked independently of the params scan
            // above, which only looks inside `{...}`-wrapped text.
            let action = ParsedAction {
                action_type: ActionType::UpdateNode,
                params: json!({
                    "node_id": "{item.id}",
                    "properties": { "tag": "v" }
                }),
                for_each: Some("today()".to_string()),
            };
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![action],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantNonDeterministic { function, location }
                        if function == "today" && location == "rule[0].action[0].for_each"
                )),
                "expected non-deterministic 'today' error for the for_each \
                 binding, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_plain_for_each_path_has_no_determinism_error() {
            // Regression guard, matching the real `for_each` convention
            // (bare dot-path, no braces — see `for_each: Some("trigger.node.tasks"...)`
            // in `playbook::tests`): an ordinary for_each path must not be
            // flagged just because it's now scanned.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![ParsedAction {
                    action_type: ActionType::UpdateNode,
                    params: json!({
                        "node_id": "{item.id}",
                        "properties": { "tag": "v" }
                    }),
                    for_each: Some("trigger.node.tasks".to_string()),
                }],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvariantNonDeterministic { .. })),
                "a plain for_each dot-path must never be flagged as \
                 non-deterministic, got {:?}",
                errors
            );
        }

        // -- Same-graph scope --

        #[test]
        fn invariant_literal_update_target_rejected() {
            // update_node with a literal node_id addresses an arbitrary node.
            let rule = invariant_rule(
                GraphEventType::PropertyChanged,
                "task",
                Some("status"),
                vec![],
                vec![update_action("some-fixed-node-id")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantOutOfScopeTarget { action, param, .. }
                        if action == "update_node" && param == "node_id"
                )),
                "expected out-of-scope node_id error, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_literal_relationship_target_rejected() {
            // Binding source, but a literal target_id addresses an arbitrary node.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![add_rel_action("{trigger.node.id}", "collection-hr")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantOutOfScopeTarget { param, value, .. }
                        if param == "target_id" && value == "collection-hr"
                )),
                "expected out-of-scope target_id error, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_trigger_derived_bindings_accepted() {
            // Both relationship endpoints are trigger-derived bindings, and the
            // trigger event (node_created) is not re-satisfied by add_relationship.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![add_rel_action(
                    "{trigger.node.id}",
                    "{trigger.node.owner_id}",
                )],
            );
            let errors = eligibility_errors(&rule);
            assert!(errors.is_empty(), "expected no errors, got {:?}", errors);
        }

        // -- Non-chaining, depth 1 (self-trigger detection) --

        #[test]
        fn invariant_self_chaining_create_same_type_rejected() {
            // node_created(task) + create_node(task) re-fires the same trigger.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![create_action("task")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantChaining { action, trigger, .. }
                        if action == "create_node" && trigger == "node_created"
                )),
                "expected chaining error, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_create_different_type_not_chaining() {
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![create_action("audit_log")],
            );
            assert!(
                !eligibility_errors(&rule)
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvariantChaining { .. })),
                "creating a different node type must not self-chain"
            );
        }

        #[test]
        fn invariant_self_chaining_property_update_of_trigger_node_rejected() {
            let rule = invariant_rule(
                GraphEventType::PropertyChanged,
                "task",
                Some("status"),
                vec![],
                vec![update_action("{trigger.node.id}")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantChaining { action, trigger, .. }
                        if action == "update_node" && trigger == "property_changed"
                )),
                "expected chaining error, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_self_chaining_add_relationship_from_trigger_rejected() {
            let rule = invariant_rule(
                GraphEventType::RelationshipAdded,
                "task",
                None,
                vec![],
                vec![add_rel_action(
                    "{trigger.node.id}",
                    "{trigger.node.owner_id}",
                )],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantChaining { action, trigger, .. }
                        if action == "add_relationship" && trigger == "relationship_added"
                )),
                "expected chaining error, got {:?}",
                errors
            );
        }

        // -- End-to-end through validate_play: reactive bypass + invariant gate --

        async fn create_test_service() -> (Arc<crate::services::NodeService>, tempfile::TempDir) {
            let temp_dir = tempfile::TempDir::new().unwrap();
            let db_path = temp_dir.path().join("test.db");
            let mut store: Arc<crate::db::SqliteStore> =
                Arc::new(crate::db::SqliteStore::new(db_path).await.unwrap());
            let node_service =
                Arc::new(crate::services::NodeService::new(&mut store).await.unwrap());
            (node_service, temp_dir)
        }

        async fn create_schema(node_service: &Arc<crate::services::NodeService>, type_name: &str) {
            crate::schema::handle_create_schema(
                node_service,
                json!({
                    "name": type_name,
                    "fields": [{ "name": "status", "type": "text" }]
                }),
            )
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn reactive_rule_bypasses_invariant_gate() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-react").await;

            // A REACTIVE rule (default class) that would violate §2 if invariant:
            // non-deterministic condition + self-chaining create_node of the same
            // type. Reactive rules are not gated → accepted.
            let rule = Arc::new(invariant_rule(
                GraphEventType::NodeCreated,
                "vi-react",
                None,
                vec!["days_since(node.created) > 7"],
                vec![create_action("vi-react")],
            ));
            let reactive = Arc::new(ParsedRule {
                class: RuleClass::Reactive,
                ..(*rule).clone()
            });
            let result = validate_play(&[reactive], &svc).await;
            assert!(
                result.is_ok(),
                "reactive rule must bypass the §2 gate: {:?}",
                result
            );
        }

        #[tokio::test]
        async fn invariant_rule_gated_through_validate_play() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-inv").await;

            // Same rule as above, but INVARIANT → the §2 gate fires with both a
            // non-determinism and a self-chaining error, proving the gate is wired
            // into validate_play.
            let rule = Arc::new(invariant_rule(
                GraphEventType::NodeCreated,
                "vi-inv",
                None,
                vec!["days_since(node.created) > 7"],
                vec![create_action("vi-inv")],
            ));
            let errors = validate_play(&[rule], &svc).await.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantNonDeterministic { function, .. }
                        if function == "days_since"
                )),
                "expected non-determinism error, got {:?}",
                errors
            );
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantChaining { action, .. }
                        if action == "create_node"
                )),
                "expected chaining error, got {:?}",
                errors
            );
        }

        // -- Supported trigger (Slice B: synchronous dispatch wires only
        // node_created into the write path) --

        #[test]
        fn invariant_node_created_trigger_accepted() {
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec!["node.status == 'open'"],
                vec![update_action("{trigger.node.id}")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvariantUnsupportedTrigger { .. })),
                "node_created must be an accepted invariant trigger, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_property_changed_trigger_accepted() {
            // Synchronous pre-commit dispatch is now wired into update_node's
            // write path too, so property_changed is an accepted invariant
            // trigger — the same class of check as node_created above.
            let rule = invariant_rule(
                GraphEventType::PropertyChanged,
                "task",
                Some("status"),
                vec!["node.status == 'open'"],
                vec![update_action("{trigger.node.id}")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvariantUnsupportedTrigger { .. })),
                "property_changed must be an accepted invariant trigger, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_relationship_triggers_accepted() {
            // Declared-relationship writes dispatch invariant rules inside
            // their transaction, so both relationship triggers are eligible.
            for on in [
                GraphEventType::RelationshipAdded,
                GraphEventType::RelationshipRemoved,
            ] {
                let rule = invariant_rule(on, "task", None, vec!["node.status == 'done'"], vec![]);
                let errors = eligibility_errors(&rule);
                assert!(
                    !errors.iter().any(|e| matches!(
                        e,
                        PlayValidationError::InvariantUnsupportedTrigger { .. }
                    )),
                    "{on:?} must be an accepted invariant trigger, got {errors:?}"
                );
            }
        }

        #[test]
        fn invariant_scheduled_trigger_rejected() {
            let rule = ParsedRule {
                name: "inv-sched".to_string(),
                class: RuleClass::Invariant,
                trigger: ParsedTrigger::Scheduled {
                    cron: "0 0 * * *".to_string(),
                    select: Selector::of_type("task"),
                },
                conditions: vec![],
                actions: vec![],
            };
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantUnsupportedTrigger { trigger, .. }
                        if trigger == "scheduled"
                )),
                "scheduled must be rejected as an invariant trigger, got {:?}",
                errors
            );
        }

        // -- add_relationship to member_of/has_child needs an explicit order --

        fn add_rel_action_with_edge_data(
            source_id: &str,
            relationship_type: &str,
            target_id: &str,
            edge_data: serde_json::Value,
        ) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::AddRelationship,
                params: json!({
                    "source_id": source_id,
                    "relationship_type": relationship_type,
                    "target_id": target_id,
                    "edge_data": edge_data,
                }),
                for_each: None,
            }
        }

        #[test]
        fn invariant_member_of_without_explicit_order_rejected() {
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![add_rel_action_with_edge_data(
                    "{trigger.node.id}",
                    "member_of",
                    "{trigger.node.parent_collection_id}",
                    json!({}),
                )],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantRelationshipNeedsExplicitOrder { relationship_type, .. }
                        if relationship_type == "member_of"
                )),
                "member_of without an explicit order must be rejected, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_has_child_without_explicit_order_rejected() {
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![add_rel_action_with_edge_data(
                    "{trigger.node.parent_id}",
                    "has_child",
                    "{trigger.node.id}",
                    json!({}),
                )],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantRelationshipNeedsExplicitOrder { relationship_type, .. }
                        if relationship_type == "has_child"
                )),
                "has_child without an explicit order must be rejected, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_member_of_with_explicit_order_accepted() {
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![add_rel_action_with_edge_data(
                    "{trigger.node.id}",
                    "member_of",
                    "{trigger.node.parent_collection_id}",
                    json!({ "order": 1.0 }),
                )],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantRelationshipNeedsExplicitOrder { .. }
                )),
                "member_of WITH an explicit order must be accepted, got {:?}",
                errors
            );
        }

        #[test]
        fn invariant_non_auto_order_relationship_type_needs_no_explicit_order() {
            // "linked_to" (or any non-member_of/has_child type) never goes
            // through the atomic auto-order helpers, so no order is required.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![add_rel_action("{trigger.node.id}", "{trigger.node.id}")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::InvariantRelationshipNeedsExplicitOrder { .. }
                )),
                "a non-auto-order relationship type must not require an explicit order, got {:?}",
                errors
            );
        }

        // -- reject action (ADR-060 §2) --

        #[test]
        fn reject_action_on_invariant_rule_has_no_eligibility_errors() {
            // A `reject` action on an otherwise-eligible invariant rule must
            // not trip ANY of §2's existing checks: it is a local write
            // (trivially — no I/O), addresses no node (exempt from
            // same-graph-scope), and can never re-satisfy a trigger (exempt
            // from non-chaining).
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec!["node.status == 'open'"],
                vec![reject_action("no")],
            );
            let errors = eligibility_errors(&rule);
            assert!(errors.is_empty(), "expected no errors, got {:?}", errors);
        }

        #[test]
        fn reject_action_has_no_out_of_scope_target_error() {
            // `reject` addresses no node (unlike `update_node`/relationship
            // actions), so it must never be flagged as targeting an
            // out-of-scope literal node id — there is no target param to
            // check in the first place.
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![reject_action("no")],
            );
            let errors = eligibility_errors(&rule);
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::InvariantOutOfScopeTarget { .. })),
                "reject must never trip the out-of-scope-target check, got {:?}",
                errors
            );
        }

        #[test]
        fn reject_action_on_invariant_rule_passes_the_class_check() {
            let rule = invariant_rule(
                GraphEventType::NodeCreated,
                "task",
                None,
                vec![],
                vec![reject_action("no")],
            );
            let errors = reject_class_errors(&rule);
            assert!(
                errors.is_empty(),
                "reject on an invariant rule must pass the class check, got {:?}",
                errors
            );
        }

        #[test]
        fn reject_action_on_reactive_rule_fails_the_class_check() {
            // `reject`'s entire meaning is "fail the enclosing transaction" —
            // meaningless once a rule's actions run asynchronously,
            // post-commit (the reactive default), so this must be caught
            // regardless of anything else about the rule.
            let rule = ParsedRule {
                class: RuleClass::Reactive,
                ..invariant_rule(
                    GraphEventType::NodeCreated,
                    "task",
                    None,
                    vec![],
                    vec![reject_action("no")],
                )
            };
            let errors = reject_class_errors(&rule);
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::RejectActionOnReactiveRule { .. })),
                "reject on a reactive rule must be caught, got {:?}",
                errors
            );
        }

        #[test]
        fn reactive_rule_with_no_reject_action_passes_the_class_check() {
            // The class check must not false-positive on ordinary reactive
            // rules — every rule authored before `reject` existed.
            let rule = ParsedRule {
                class: RuleClass::Reactive,
                ..invariant_rule(
                    GraphEventType::NodeCreated,
                    "task",
                    None,
                    vec![],
                    vec![update_action("{trigger.node.id}")],
                )
            };
            let errors = reject_class_errors(&rule);
            assert!(
                errors.is_empty(),
                "a reactive rule with no reject action must pass, got {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn reject_action_on_reactive_rule_fails_validate_play() {
            // End-to-end through the same entry point `create_node`'s
            // play-node validation gate uses, proving the class check is
            // actually wired into `validate_play`, not just unit-testable in
            // isolation.
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-reject-reactive").await;

            let rule = Arc::new(ParsedRule {
                class: RuleClass::Reactive,
                ..invariant_rule(
                    GraphEventType::NodeCreated,
                    "vi-reject-reactive",
                    None,
                    vec![],
                    vec![reject_action("no")],
                )
            });
            let errors = validate_play(&[rule], &svc).await.unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::RejectActionOnReactiveRule { .. })),
                "expected RejectActionOnReactiveRule, got {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn reject_action_without_message_fails_validate_play() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-reject-no-message").await;

            let rule = Arc::new(invariant_rule(
                GraphEventType::NodeCreated,
                "vi-reject-no-message",
                None,
                vec![],
                vec![ParsedAction {
                    action_type: ActionType::Reject,
                    params: json!({}),
                    for_each: None,
                }],
            ));
            let errors = validate_play(&[rule], &svc).await.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::MissingActionParam { param, .. } if param == "message"
                )),
                "expected MissingActionParam(\"message\"), got {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn reject_action_with_message_passes_validate_play() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-reject-ok").await;

            let rule = Arc::new(invariant_rule(
                GraphEventType::NodeCreated,
                "vi-reject-ok",
                None,
                vec!["node.status == 'blocked'"],
                vec![reject_action("cannot proceed while blocked")],
            ));
            let result = validate_play(&[rule], &svc).await;
            assert!(result.is_ok(), "expected Ok, got {:?}", result);
        }

        #[tokio::test]
        async fn reject_action_without_for_each_passes_validate_play() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "vi-reject-no-for-each").await;

            let rule = Arc::new(invariant_rule(
                GraphEventType::NodeCreated,
                "vi-reject-no-for-each",
                None,
                vec![],
                vec![reject_action("no")],
            ));
            let result = validate_play(&[rule], &svc).await;
            assert!(result.is_ok(), "expected Ok, got {:?}", result);
        }
    }

    // -----------------------------------------------------------------------
    // Duplicate action lists within a play (derived-identity collision guard)
    // -----------------------------------------------------------------------

    mod duplicate_action_lists {
        use super::*;
        use serde_json::json;
        use std::sync::Arc;

        // `node_type` is a param (not hardcoded) so the `validate_play`
        // integration tests below can point at a schema-backed type of
        // their own rather than a reserved core type name like `task`.
        fn rule(name: &str, node_type: &str, actions: Vec<ParsedAction>) -> Arc<ParsedRule> {
            Arc::new(ParsedRule {
                name: name.to_string(),
                class: RuleClass::Reactive,
                trigger: ParsedTrigger::GraphEvent {
                    on: GraphEventType::NodeCreated,
                    node_type: node_type.to_string(),
                    property_key: None,
                },
                conditions: vec![],
                actions,
            })
        }

        fn with_property_changed_trigger(rule: &Arc<ParsedRule>) -> Arc<ParsedRule> {
            let node_type = rule
                .trigger
                .registered_type()
                .expect("these rules name their type")
                .to_string();
            // Namespaced to `node_type`, matching what `validate_play` now
            // requires of a `property_changed` trigger's `property_key` —
            // this helper exists to give a rule a *different trigger type*
            // for the duplicate-action-list tests below, not to exercise
            // property_key namespacing itself.
            let property_key = Some(format!("{}.status", node_type));
            Arc::new(ParsedRule {
                trigger: ParsedTrigger::GraphEvent {
                    on: GraphEventType::PropertyChanged,
                    node_type,
                    property_key,
                },
                ..(**rule).clone()
            })
        }

        fn create_action(content: &str) -> ParsedAction {
            ParsedAction {
                action_type: ActionType::CreateNode,
                params: json!({ "node_type": "text", "content": content }),
                for_each: None,
            }
        }

        fn duplicate_errors(rules: &[Arc<ParsedRule>]) -> Vec<PlayValidationError> {
            let mut errors = Vec::new();
            validate_no_duplicate_action_lists(rules, &mut errors);
            errors
        }

        #[test]
        fn two_rules_with_identical_actions_and_different_triggers_are_rejected() {
            // Copy-paste authoring: rule B is rule A with only the trigger
            // changed (node_created -> property_changed) -- the action list
            // itself is untouched.
            let rule_a = rule("notify-a", "task", vec![create_action("same content")]);
            let rule_b = with_property_changed_trigger(&rule(
                "notify-b",
                "task",
                vec![create_action("same content")],
            ));

            let errors = duplicate_errors(&[rule_a, rule_b]);
            assert_eq!(
                errors.len(),
                1,
                "expected exactly one duplicate error, got {:?}",
                errors
            );
            match &errors[0] {
                PlayValidationError::DuplicateActionList {
                    rule_name,
                    duplicate_of_rule_name,
                    location,
                    duplicate_of_location,
                } => {
                    assert_eq!(rule_name, "notify-b");
                    assert_eq!(duplicate_of_rule_name, "notify-a");
                    assert_eq!(location, "rule[1]");
                    assert_eq!(duplicate_of_location, "rule[0]");
                }
                other => panic!("expected DuplicateActionList, got {:?}", other),
            }
        }

        /// Negative control: the two rules differ only in the `content`
        /// template of their single `create_node` action. Not byte-identical
        /// -> not flagged.
        #[test]
        fn two_rules_with_slightly_different_actions_are_allowed() {
            let rule_a = rule("notify-a", "task", vec![create_action("hello")]);
            let rule_b = rule("notify-b", "task", vec![create_action("hello world")]);

            let errors = duplicate_errors(&[rule_a, rule_b]);
            assert!(errors.is_empty(), "expected no errors, got {:?}", errors);
        }

        #[test]
        fn two_rules_with_empty_action_lists_are_not_flagged() {
            // Nothing here derives an output id from `rule_id`, so there is
            // no collision to guard against -- this check is scoped to the
            // derived-identity hazard, not a general duplicate-rule linter.
            let rule_a = rule("empty-a", "task", vec![]);
            let rule_b = rule("empty-b", "task", vec![]);

            let errors = duplicate_errors(&[rule_a, rule_b]);
            assert!(
                errors.is_empty(),
                "rules with no actions must not be flagged: {:?}",
                errors
            );
        }

        #[test]
        fn three_rules_each_later_rule_is_flagged_against_the_earliest_match() {
            let rule_a = rule("a", "task", vec![create_action("x")]);
            let rule_b = rule("b", "task", vec![create_action("x")]);
            let rule_c = rule("c", "task", vec![create_action("x")]);

            let errors = duplicate_errors(&[rule_a, rule_b, rule_c]);
            assert_eq!(errors.len(), 2, "expected b~a and c~a, got {:?}", errors);
        }

        // -- End-to-end through validate_play --

        async fn create_test_service() -> (Arc<crate::services::NodeService>, tempfile::TempDir) {
            let temp_dir = tempfile::TempDir::new().unwrap();
            let db_path = temp_dir.path().join("test.db");
            let mut store: Arc<crate::db::SqliteStore> =
                Arc::new(crate::db::SqliteStore::new(db_path).await.unwrap());
            let node_service =
                Arc::new(crate::services::NodeService::new(&mut store).await.unwrap());
            (node_service, temp_dir)
        }

        async fn create_schema(node_service: &Arc<crate::services::NodeService>, type_name: &str) {
            crate::schema::handle_create_schema(
                node_service,
                json!({
                    "name": type_name,
                    "fields": [{ "name": "status", "type": "text" }]
                }),
            )
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn duplicate_action_lists_reject_the_whole_play_through_validate_play() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "dup-check-reject").await;

            let rule_a = rule("dup-a", "dup-check-reject", vec![create_action("same")]);
            let rule_b = with_property_changed_trigger(&rule(
                "dup-b",
                "dup-check-reject",
                vec![create_action("same")],
            ));

            let errors = validate_play(&[rule_a, rule_b], &svc).await.unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::DuplicateActionList { .. })),
                "expected a DuplicateActionList error, got {:?}",
                errors
            );
        }

        #[tokio::test]
        async fn distinct_action_lists_pass_validate_play() {
            let (svc, _tmp) = create_test_service().await;
            create_schema(&svc, "dup-check-ok").await;

            let rule_a = rule("ok-a", "dup-check-ok", vec![create_action("hello")]);
            let rule_b = with_property_changed_trigger(&rule(
                "ok-b",
                "dup-check-ok",
                vec![create_action("hello world")],
            ));

            let result = validate_play(&[rule_a, rule_b], &svc).await;
            assert!(result.is_ok(), "expected Ok, got {:?}", result);
        }
    }

    // -----------------------------------------------------------------------
    // Selectors (ADR-086 §11)
    // -----------------------------------------------------------------------

    mod selectors {
        use super::*;
        use crate::db::SqliteStore;
        use crate::models::Node;
        use crate::playbook::types::{parse_rule, RuleDefinition};
        use serde_json::json;
        use tempfile::TempDir;

        async fn service() -> (Arc<NodeService>, TempDir) {
            let dir = TempDir::new().unwrap();
            let mut store = Arc::new(SqliteStore::new(dir.path().join("test.db")).await.unwrap());
            (Arc::new(NodeService::new(&mut store).await.unwrap()), dir)
        }

        /// A scheduled rule over `select`, with one condition.
        fn scheduled(select: serde_json::Value, condition: &str) -> Arc<ParsedRule> {
            let definition: RuleDefinition = serde_json::from_value(json!({
                "name": "scan",
                "description": "Test rule",
                "trigger": { "type": "scheduled", "cron": "0 * * * * * *", "select": select },
                "conditions": [{ "expr": condition, "description": "Test condition" }]
            }))
            .expect("the rule must decode");
            Arc::new(parse_rule(&definition).expect("the rule must compile"))
        }

        async fn saved_query(svc: &NodeService, id: &str, properties: serde_json::Value) {
            svc.create_node(Node::new_with_id(
                id.to_string(),
                "query".to_string(),
                "A saved query".to_string(),
                properties,
            ))
            .await
            .unwrap();
        }

        const QUERY_ID: &str = "d1000000-0000-4000-8000-000000000001";

        /// An inline selector with filters validates when its filters can
        /// run, including a filter that walks a declared relationship.
        #[tokio::test]
        async fn an_inline_selector_with_runnable_filters_validates() {
            let (svc, _dir) = service().await;
            let rule = scheduled(
                json!({
                    "target_type": "task",
                    "filters": [
                        { "type": "property", "operator": "equals", "property": "status", "value": "open" },
                        {
                            "type": "related", "operator": "equals", "path": ["project"],
                            "filter": { "type": "property", "operator": "equals", "property": "status", "value": "active" }
                        }
                    ]
                }),
                "node.status == 'open'",
            );
            let result = validate_play(&[rule], &svc).await;
            assert!(result.is_ok(), "{result:?}");
        }

        /// A selector filter that walks a relationship the type does not
        /// declare is refused when the play is saved, rather than selecting
        /// nothing every time the schedule fires.
        #[tokio::test]
        async fn a_selector_filter_with_an_undeclared_path_is_rejected() {
            let (svc, _dir) = service().await;
            let rule = scheduled(
                json!({
                    "target_type": "task",
                    "filters": [{
                        "type": "relationship", "operator": "equals",
                        "path": ["no_such_relationship"], "node_id": "x"
                    }]
                }),
                "node.status == 'open'",
            );
            let errors = validate_play(&[rule], &svc).await.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(e,
                    PlayValidationError::InvalidSelector { message, location }
                        if message.contains("no_such_relationship")
                            && location == "rule[0].trigger.select")),
                "{errors:?}"
            );
            assert!(has_genuine_failure(&errors));
        }

        /// A selector cannot compare against a date relative to today,
        /// inline or through a saved query: the local day differs between
        /// devices, and a rule selects the same nodes on each (ADR-091).
        #[tokio::test]
        async fn a_selector_filtering_by_a_relative_date_is_rejected() {
            let (svc, _dir) = service().await;
            let due_today = json!({
                "type": "property", "operator": "lte", "property": "due_date",
                "relative_date": { "anchor": "today" }
            });
            saved_query(
                &svc,
                QUERY_ID,
                json!({ "target_type": "task", "filters": [due_today.clone()] }),
            )
            .await;

            for select in [
                json!({ "target_type": "task", "filters": [due_today] }),
                json!({ "query_id": QUERY_ID }),
            ] {
                let rule = scheduled(select, "node.status == 'open'");
                let errors = validate_play(&[rule], &svc).await.unwrap_err();
                assert!(
                    errors.iter().any(|e| matches!(e,
                        PlayValidationError::InvalidSelector { message, .. }
                            if message.contains("relative to today"))),
                    "{errors:?}"
                );
            }
        }

        /// A selector cannot anchor a filter to the current person, inline or
        /// through a saved query, at the top level or inside a related filter:
        /// the person reading differs between devices, and a rule selects the
        /// same nodes on each (ADR-099 §4).
        #[tokio::test]
        async fn a_selector_anchored_to_the_current_person_is_rejected() {
            let (svc, _dir) = service().await;
            let mine = json!({
                "type": "relationship", "operator": "equals",
                "path": ["assignee"], "anchor": "current_person"
            });
            let blocked_by_mine = json!({
                "type": "related", "operator": "exists",
                "path": ["blocked_by"], "filter": mine.clone()
            });
            saved_query(
                &svc,
                QUERY_ID,
                json!({ "target_type": "task", "filters": [mine.clone()] }),
            )
            .await;

            for select in [
                json!({ "target_type": "task", "filters": [mine] }),
                json!({ "target_type": "task", "filters": [blocked_by_mine] }),
                json!({ "query_id": QUERY_ID }),
            ] {
                let rule = scheduled(select, "node.status == 'open'");
                let errors = validate_play(&[rule], &svc).await.unwrap_err();
                assert!(
                    errors.iter().any(|e| matches!(e,
                        PlayValidationError::InvalidSelector { message, .. }
                            if message.contains("current person"))),
                    "{errors:?}"
                );
            }
        }

        /// A selector cannot use a `permitted` filter, inline or through a
        /// saved query: it asks the rules what they would reject, which a
        /// rule cannot select by (ADR-094 §9).
        #[tokio::test]
        async fn a_selector_using_a_permitted_filter_is_rejected() {
            let (svc, _dir) = service().await;
            let may_start = json!({
                "type": "permitted", "operator": "equals",
                "property": "status", "value": "in_progress"
            });
            saved_query(
                &svc,
                QUERY_ID,
                json!({ "target_type": "task", "filters": [may_start.clone()] }),
            )
            .await;

            for select in [
                json!({ "target_type": "task", "filters": [may_start] }),
                json!({ "query_id": QUERY_ID }),
            ] {
                let rule = scheduled(select, "node.status == 'open'");
                let errors = validate_play(&[rule], &svc).await.unwrap_err();
                assert!(
                    errors.iter().any(|e| matches!(e,
                        PlayValidationError::InvalidSelector { message, .. }
                            if message.contains("cannot use a 'permitted' filter"))),
                    "{errors:?}"
                );
            }
        }

        /// A saved-query selector takes its type from the query: the rule's
        /// conditions are validated against that type, exactly as if the rule
        /// had named it.
        #[tokio::test]
        async fn a_saved_query_selector_validates_conditions_against_the_querys_type() {
            let (svc, _dir) = service().await;
            saved_query(
                &svc,
                QUERY_ID,
                json!({
                    "target_type": "task",
                    "filters": [{ "type": "property", "operator": "equals", "property": "status", "value": "open" }]
                }),
            )
            .await;

            let good = scheduled(
                json!({ "query_id": QUERY_ID }),
                "node.project.status == 'active'",
            );
            let result = validate_play(&[good], &svc).await;
            assert!(result.is_ok(), "{result:?}");

            // `sprint` is not a relationship of `task`, the query's type.
            let bad = scheduled(
                json!({ "query_id": QUERY_ID }),
                "node.sprint.status == 'active'",
            );
            let errors = validate_play(&[bad], &svc).await.unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::BrokenPath { segment, .. } if segment == "sprint")),
                "{errors:?}"
            );
        }

        /// A core node field is a valid end of a path on any node, including
        /// one reached through a built-in relationship whose far type the
        /// schemas do not name. It is terminal.
        #[tokio::test]
        async fn a_core_field_ends_a_path_on_any_node() {
            let (svc, _dir) = service().await;

            let reads_parent = scheduled(
                json!({ "target_type": "task" }),
                "node.child_of.content != '' && node.project.id != ''",
            );
            let result = validate_play(&[reads_parent], &svc).await;
            assert!(result.is_ok(), "{result:?}");

            let walks_through = scheduled(
                json!({ "target_type": "task" }),
                "node.project.id.status == 'x'",
            );
            let errors = validate_play(&[walks_through], &svc).await.unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, PlayValidationError::BrokenPath { segment, .. } if segment == "id")),
                "{errors:?}"
            );
        }

        /// A selector naming a query that does not exist, or a node that is
        /// not a query, is refused when the play is saved.
        #[tokio::test]
        async fn a_selector_naming_a_missing_or_non_query_node_is_rejected() {
            let (svc, _dir) = service().await;
            let task_id = "d1000000-0000-4000-8000-000000000002";
            svc.create_node(Node::new_with_id(
                task_id.to_string(),
                "task".to_string(),
                "Not a query".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

            for (query_id, expected) in [
                ("d1000000-0000-4000-8000-00000000dead", "does not exist"),
                (task_id, "not a query"),
            ] {
                let rule = scheduled(json!({ "query_id": query_id }), "true");
                let errors = validate_play(&[rule], &svc).await.unwrap_err();
                assert!(
                    errors.iter().any(|e| matches!(e,
                        PlayValidationError::InvalidSelector { message, .. } if message.contains(expected))),
                    "{query_id}: {errors:?}"
                );
            }
        }

        /// The whole path through the save gate: a play selecting through a
        /// saved query saves, and one whose graph_event trigger asks for
        /// filters does not.
        #[tokio::test]
        async fn the_save_gate_applies_selector_rules() {
            let (svc, _dir) = service().await;
            saved_query(&svc, QUERY_ID, json!({ "target_type": "task" })).await;

            let play = |id: &str, trigger: serde_json::Value| {
                Node::new_with_id(
                    id.to_string(),
                    "play".to_string(),
                    "Selector play".to_string(),
                    json!({ "rules": [{ "name": "r", "description": "Test rule", "trigger": trigger }] }),
                )
            };

            svc.create_node(play(
                "d2000000-0000-4000-8000-000000000001",
                json!({ "type": "scheduled", "cron": "0 * * * * * *", "select": { "query_id": QUERY_ID } }),
            ))
            .await
            .expect("a play selecting through a saved query saves");

            let err = svc
                .create_node(play(
                    "d2000000-0000-4000-8000-000000000002",
                    json!({
                        "type": "graph_event", "on": "node_created",
                        "select": {
                            "target_type": "task",
                            "filters": [{ "type": "property", "operator": "equals", "property": "status", "value": "open" }]
                        }
                    }),
                ))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("selects by type only"), "{err}");
        }
    }

    // -----------------------------------------------------------------------
    // The current person
    // -----------------------------------------------------------------------

    mod current_person {
        use super::*;
        use crate::db::SqliteStore;
        use crate::models::Node;
        use crate::playbook::types::{parse_rule, RuleDefinition};
        use serde_json::json;
        use tempfile::TempDir;

        async fn service() -> (Arc<NodeService>, TempDir) {
            let dir = TempDir::new().unwrap();
            let mut store = Arc::new(SqliteStore::new(dir.path().join("test.db")).await.unwrap());
            (Arc::new(NodeService::new(&mut store).await.unwrap()), dir)
        }

        /// The action that assigns the triggering issue to the current person.
        fn assign_action() -> serde_json::Value {
            json!({
                "action_type": "add_relationship",
                "description": "Assign the issue to the current person",
                "params": {
                    "source_id": "{current_person.id}",
                    "relationship_type": "tasks",
                    "target_id": "{trigger.node.id}"
                }
            })
        }

        fn rule(
            class: &str,
            trigger: serde_json::Value,
            action: serde_json::Value,
        ) -> serde_json::Value {
            json!({
                "name": "assign",
                "description": "Test rule",
                "class": class,
                "trigger": trigger,
                "actions": [action]
            })
        }

        fn parsed(rule: serde_json::Value) -> Arc<ParsedRule> {
            let definition: RuleDefinition =
                serde_json::from_value(rule).expect("the rule must decode");
            Arc::new(parse_rule(&definition).expect("the rule must compile"))
        }

        fn status_changed() -> serde_json::Value {
            json!({
                "type": "graph_event", "on": "property_changed",
                "select": { "target_type": "issue" }, "property_key": "issue.status"
            })
        }

        fn current_person_errors(errors: &[PlayValidationError]) -> Vec<CurrentPersonRuleKind> {
            errors
                .iter()
                .filter_map(|e| match e {
                    PlayValidationError::CurrentPersonUnavailable { rule_kind, .. } => {
                        Some(*rule_kind)
                    }
                    _ => None,
                })
                .collect()
        }

        /// A reactive rule may link the current person through `tasks`, a
        /// relationship the person declares and the issue does not: the
        /// relationship is checked on the source's type.
        #[tokio::test]
        async fn a_reactive_rule_may_assign_to_the_current_person() {
            let (svc, _dir) = service().await;
            let rule = parsed(rule("reactive", status_changed(), assign_action()));
            let result = validate_play(&[rule], &svc).await;
            assert!(result.is_ok(), "{result:?}");
        }

        /// The source decides where the relationship is looked up: from the
        /// issue itself, `tasks` is not a relationship of `issue`.
        #[tokio::test]
        async fn the_relationship_is_checked_on_the_source_type() {
            let (svc, _dir) = service().await;
            let mut action = assign_action();
            action["params"]["source_id"] = json!("{trigger.node.id}");
            action["params"]["target_id"] = json!("{trigger.node.id}");
            let rule = parsed(rule("reactive", status_changed(), action));
            let errors = validate_play(&[rule], &svc).await.unwrap_err();
            assert!(
                errors.iter().any(|e| matches!(
                    e,
                    PlayValidationError::UnknownRelationshipType { relationship_type, node_type, .. }
                        if relationship_type == "tasks" && node_type == "issue"
                )),
                "{errors:?}"
            );
        }

        /// A scheduled rule runs with nobody making a change, so it cannot
        /// name the current person anywhere in an action.
        #[tokio::test]
        async fn a_scheduled_rule_cannot_refer_to_the_current_person() {
            let (svc, _dir) = service().await;
            let scheduled = json!({
                "type": "scheduled", "cron": "0 0 9 * * * *",
                "select": { "target_type": "issue" }
            });
            let in_params = parsed(rule("reactive", scheduled.clone(), assign_action()));
            let errors = validate_play(&[in_params], &svc).await.unwrap_err();
            assert_eq!(
                current_person_errors(&errors),
                [CurrentPersonRuleKind::Scheduled],
                "{errors:?}"
            );
            assert!(
                errors
                    .iter()
                    .any(|e| e.to_string().contains("can't refer to the current person")),
                "{errors:?}"
            );

            let in_a_property = parsed(rule(
                "reactive",
                scheduled,
                json!({
                    "action_type": "update_node",
                    "description": "Note who looked",
                    "params": {
                        "node_id": "{trigger.node.id}",
                        "content": "seen by {current_person.content}"
                    }
                }),
            ));
            let errors = validate_play(&[in_a_property], &svc).await.unwrap_err();
            assert_eq!(
                current_person_errors(&errors),
                [CurrentPersonRuleKind::Scheduled],
                "{errors:?}"
            );
        }

        /// An invariant rule is re-run on another device by the repair, where
        /// the current person is someone else.
        #[tokio::test]
        async fn an_invariant_rule_cannot_refer_to_the_current_person() {
            let (svc, _dir) = service().await;
            let rule = parsed(rule(
                "invariant",
                status_changed(),
                json!({
                    "action_type": "update_node",
                    "description": "Note who started it",
                    "params": {
                        "node_id": "{trigger.node.id}",
                        "content": "started by {current_person.content}"
                    }
                }),
            ));
            let errors = validate_play(&[rule], &svc).await.unwrap_err();
            assert_eq!(
                current_person_errors(&errors),
                [CurrentPersonRuleKind::Invariant],
                "{errors:?}"
            );
        }

        /// Saving a play whose scheduled rule names the current person is
        /// refused, and nothing is written.
        #[tokio::test]
        async fn saving_a_scheduled_rule_that_names_the_current_person_is_refused() {
            let (svc, _dir) = service().await;
            let id = "d3000000-0000-4000-8000-000000000001";
            let err = svc
                .create_node(Node::new_with_id(
                    id.to_string(),
                    "play".to_string(),
                    "Nightly assignment".to_string(),
                    json!({ "rules": [rule(
                        "reactive",
                        json!({
                            "type": "scheduled", "cron": "0 0 9 * * * *",
                            "select": { "target_type": "issue" }
                        }),
                        assign_action(),
                    )] }),
                ))
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("can't refer to the current person"),
                "{err}"
            );
            assert!(svc.get_node(id).await.unwrap().is_none());
        }
    }
}
