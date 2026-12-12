//! Plays that ship with the product (ADR-060 §8, ADR-079).
//!
//! A core Play is seeded as an ordinary, user-visible play node carrying
//! `properties._seed.default_rules` — the same DB-seeded, user-modifiable
//! pattern prompts and skills use. It can be inspected, edited, disabled or
//! reset to its shipped default like any other play; see [`super::seeded`].
//!
//! Core Plays are one of the seed tables (ADR-086 §10): each is a
//! [`NodeTemplate`] reconciled by its fixed id on every open, like a seeded
//! skill. A Play added in a later release reaches an existing database, a
//! shipped change replaces a Play nobody edited, and a Play the user edited
//! is kept, with the shipped change recorded for them to decide on (ADR-072,
//! ADR-094 §8). A Play has no body, so its one aspect is its config.

use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};
use crate::services::error::NodeServiceError;
use crate::services::NodeService;
use serde_json::json;

/// Node id of the parent-task completion rollup Play (ADR-079).
///
/// A fixed literal UUID rather than one minted per install: ADR-060 §5 keys
/// cross-Play rule ordering on the Play node id, so a random id would make two
/// devices order the same rules differently. A seeded node's identity is its
/// id (ADR-086 §10).
pub const PARENT_TASK_COMPLETION_PLAY_ID: &str = "5dc9b580-8840-4d02-b89d-9aa16ac552fd";

// The rules of the spec and decision model (ADR-092 §6). Each id is a
// fixed literal UUID for the reason given on
// [`PARENT_TASK_COMPLETION_PLAY_ID`].
/// Node id of the spec approval Play.
pub const SPEC_APPROVAL_PLAY_ID: &str = "3d139d11-c3b7-42d5-b638-f2a2b41e1674";
/// Node id of the task blockers Play.
pub const TASK_BLOCKERS_PLAY_ID: &str = "d9ea23d8-9e20-4cfa-9abe-6c86f2164765";
/// Node id of the issue criteria Play.
pub const ISSUE_CRITERIA_PLAY_ID: &str = "95796b4d-f078-44f8-807b-8a2e92167a2d";
/// Node id of the superseded lock Play.
pub const SUPERSEDED_LOCK_PLAY_ID: &str = "54159daf-f37d-47f9-a337-bf644d1f0db2";

/// Node id of the task spec Play (ADR-097 §2, §6).
pub const TASK_SPEC_PLAY_ID: &str = "c4a8e1b6-2f73-4d95-a0b8-7e5d3c91f2a4";

/// Node id of the issue findings Play (ADR-092 §6, §8).
pub const ISSUE_FINDINGS_PLAY_ID: &str = "b2f6a0d4-7c19-4e8a-95d3-1a4c8e6f7b20";

/// Node id of the decision acceptance Play.
pub const DECISION_ACCEPTANCE_PLAY_ID: &str = "9fa3608f-d872-4dff-b721-0c984c00d29c";
/// Node id of the decision in-effect Play.
pub const DECISION_IN_EFFECT_PLAY_ID: &str = "1da5e58f-64e4-414e-ab36-029da3931b09";

/// Node id of the issue project Play.
pub const ISSUE_PROJECT_PLAY_ID: &str = "e7c3b95a-4d12-4a68-b0f4-6a1d9c2e8f35";

/// Node id of the issue pull request Play.
pub const ISSUE_PULL_REQUEST_PLAY_ID: &str = "68127907-e726-4e81-81bb-446c6565e03c";

/// Node id of the issue assignment Play.
pub const ISSUE_ASSIGNMENT_PLAY_ID: &str = "89fb15bf-3d72-4df6-a718-8f733221c5a5";

/// Node id of the task needs-input Play.
pub const TASK_NEEDS_INPUT_PLAY_ID: &str = "7f4e9c21-8b3d-4a65-9e12-5c3a8d1f4b06";

/// The id of every Play that ships with the product: the core play table, in
/// the order the plays are seeded.
pub const CORE_PLAY_IDS: &[&str] = &[
    PARENT_TASK_COMPLETION_PLAY_ID,
    SPEC_APPROVAL_PLAY_ID,
    TASK_BLOCKERS_PLAY_ID,
    ISSUE_CRITERIA_PLAY_ID,
    SUPERSEDED_LOCK_PLAY_ID,
    TASK_SPEC_PLAY_ID,
    ISSUE_FINDINGS_PLAY_ID,
    DECISION_ACCEPTANCE_PLAY_ID,
    DECISION_IN_EFFECT_PLAY_ID,
    ISSUE_PROJECT_PLAY_ID,
    ISSUE_PULL_REQUEST_PLAY_ID,
    ISSUE_ASSIGNMENT_PLAY_ID,
    TASK_NEEDS_INPUT_PLAY_ID,
];

/// When a task's parent is finished by its sub-tasks (ADR-079 §8). Two
/// clauses, and each asks what a node is through its `type_chain`, so a
/// subtype of `task` is a task here without being named:
///
/// - The parent is a task. Tasks are also outlined under a page, a date or a
///   project. A project has a `status` of its own, so a field's presence does
///   not tell it from a task, and writing `done` to any of them would either
///   fail and suspend the Play or finish something that is not a task.
/// - Every sub-task is done or cancelled. A child that is not a task (a
///   checkbox, a note, a project) is passed over: it neither finishes the
///   parent nor holds it open. A sub-task whose status cannot be read at
///   `task` scope fails the condition, which holds the parent open.
///
/// The parent always has a sub-task when this is evaluated: the rule fires on
/// a task, and that task is one of its parent's children. A task with no
/// sub-task is therefore never completed, whatever else is under it.
const ROLL_UP_CONDITION: &str = "'task' in node.child_of.type_chain \
     && node.child_of.has_child.all(c, !('task' in c.type_chain) \
     || c.status == 'done' || c.status == 'cancelled')";

/// The rollup rule, as shipped (ADR-079).
///
/// Trigger, condition and action in one rule:
///
/// - **Trigger** — a `task`'s `status` changes. Registered against `task`, so
///   per ADR-078 it also fires for any type extending `task`, and the
///   condition is evaluated at `task`'s scope: an extending type's own status
///   vocabulary resolves through `maps_to` before comparison, and its own
///   fields are not visible. A Play written here keeps working when an `issue`
///   type appears, without knowing `issue` exists.
/// - **Condition** — [`ROLL_UP_CONDITION`]: the parent is a task, and every
///   sub-task under it is finished. `cancelled` counts as finished alongside
///   `done`: the question is whether any work remains under the parent, not
///   whether everything succeeded.
///
/// **Single-parent assumption.** `child_of` is the outline's parent edge, and
/// the whole hierarchy is single-parent by construction: `SqliteStore::get_parent`
/// and `get_parent_id` both resolve it with `LIMIT 1`, so no read path has ever
/// contemplated a second one. A node holding two `has_child` parents is already
/// malformed with respect to that model — `create_relationship` refuses the
/// second edge (ADR-079 §3) —
/// and this Play no-ops there rather than picking a parent arbitrarily: the
/// resolver yields a `Collection` for a multi-row walk, `.has_child` cannot
/// continue from it, and the condition is simply false. That is the desired
/// failure: declining to act on a malformed hierarchy, not silently completing
/// whichever parent happened to sort first.
/// - **Action** — set the parent's `status` to `done`. Never `cancelled`: a
///   parent whose children were all cancelled has completed as a unit of work,
///   and propagating `cancelled` upward would assert an intent this Play has no
///   basis to claim.
///
/// The rule is `reactive`, not `invariant`. ADR-060 §2 restricts invariants to
/// "non-chaining, depth 1", and this rule chains by construction: its own write
/// to the parent is itself a `task` status change, which re-fires the rule with
/// the parent now in the child position. That is how the rollup reaches a
/// grandparent, and it is bounded by the engine's chain-depth cap.
///
/// The parent's own checklist is not part of the condition. The roll-up's
/// write is held to the criteria rule ([`issue_criteria_rules`]) like any
/// other. That rule reads issues only, so a plain parent task completes with
/// its sub-tasks whatever its own checkboxes say, while a parent that is an
/// issue with an unchecked item, directly under it or under its Acceptance
/// Criteria heading, is left open by the rule that says why. Checking the
/// last item afterwards is not a task status change and re-evaluates
/// nothing: a checklist gates an issue's completion and never causes it, so
/// that issue is finished by hand (ADR-079 §8).
pub fn parent_task_completion_rules() -> serde_json::Value {
    json!([{
        "name": "complete-parent-when-all-children-done",
        "description": "Mark a task done once every one of its sub-tasks is done or cancelled",
        "class": "reactive",
        "trigger": {
            "type": "graph_event",
            "on": "property_changed",
            "select": { "target_type": "task" },
            "property_key": "task.status"
        },
        "conditions": [{
            "expr": ROLL_UP_CONDITION,
            "description": "The task's parent is a task, and every sub-task it has is done or cancelled"
        }],
        "actions": [{
            "action_type": "update_node",
            "description": "Mark the parent task done",
            "params": {
                "node_id": "{trigger.node.child_of.id}",
                "properties": { "status": "done" }
            }
        }]
    }])
}

/// A play as shipped, switched on, carrying its own default for reset
/// (ADR-060 §8).
fn seeded_play(id: &str, title: &str, description: &str, rules: serde_json::Value) -> NodeTemplate {
    seeded_play_switched(id, title, description, rules, true)
}

/// A play as shipped with the given switch. A play seeded off stays off until
/// a user or another build switches it on, and that choice is an edit the
/// reconciliation keeps across restarts.
fn seeded_play_switched(
    id: &str,
    title: &str,
    description: &str,
    rules: serde_json::Value,
    enabled: bool,
) -> NodeTemplate {
    NodeTemplate {
        id: id.to_string(),
        title: title.to_string(),
        markdown_content: String::new(),
        root_node_type: "play".to_string(),
        root_properties: json!({
            "rules": rules,
            // Stated, not left to the schema default: a reset or a taken
            // update replaces what the template names, so every field a
            // user can change is named here.
            "enabled": enabled,
            "description": description,
            "_seed": { "default_rules": rules },
        }),
        child_node_type: None,
        tier: SeedTier::System,
    }
}

fn parent_task_completion_play() -> NodeTemplate {
    seeded_play(
        PARENT_TASK_COMPLETION_PLAY_ID,
        "Complete a parent task when all its sub-tasks are done",
        "When every sub-task of a task is done or cancelled, mark the parent done. Checkboxes \
         and notes under the parent are not sub-tasks, and a plain parent task completes \
         whatever its own checkboxes say. A parent that is an issue whose checklist has an \
         unchecked item is left open, and is finished by hand once the checklist is complete. \
         Reactive rules currently fire only for changes made on this device.",
        parent_task_completion_rules(),
    )
}

// ---------------------------------------------------------------------------
// The spec and decision rules (ADR-092 §6)
// ---------------------------------------------------------------------------
//
// Every rule here is an invariant that rejects: it runs inside the write's
// transaction and vetoes it (ADR-060 §2). A reactive rule could only
// complain after the fact.
//
// Rules fire on transitions, not on links. A node and its relationships are
// separate writes, so a task is created first and linked afterwards, and can
// sit in `open` while its links are assembled. What is guarded is the moment
// work advances: each rule reads the links as they stand when a status
// changes. No rule here watches a link being added or removed.
//
// A trigger's `property_key` is namespaced (`task.status`): that is the form
// an update reports, and a bare key never fires. A rule registered against a
// type also fires for every type extending it (ADR-078).
//
// A read that can find no value is `has()`-guarded: a related node's status,
// and a node's own status once it has been cleared. A missing key fails the
// whole condition, which on a reject rule means "allow", silently.
//
// A field lock reads the status as the write leaves it, so one write that
// both edits a field and supersedes the node is refused like an edit made
// afterwards: supersede in a write of its own.

/// A header whose text is `Acceptance Criteria` or `AC`, at any level and in
/// any letter case (`## Acceptance Criteria`, `#### ac`). The text a header
/// stores keeps its `#` prefix. The words are part of the Play, so a user who
/// names the section differently edits the Play.
pub(crate) const AC_HEADING: &str = concat!(
    "'header' in h.type_chain && ",
    r"h.content.matches('(?i)^#+\\s*(acceptance criteria|ac)\\s*$')"
);

/// Whether a checkbox is an unchecked one. A checkbox is the only type that
/// derives `checked` (ADR-094 §5), and on any other child it reads as `null`.
pub(crate) const UNCHECKED: &str = "c.checked == false";

/// Whether a node has an unchecked criterion: an unchecked checkbox directly
/// under it, or under a direct child that is its Acceptance Criteria heading.
/// A checkbox under any other heading is not a criterion. The second read
/// follows `has_child` from the items of the first, one further level.
pub(crate) fn has_unchecked_criterion() -> String {
    format!(
        "node.has_child.exists(c, {UNCHECKED}) || \
         node.has_child.exists(h, {AC_HEADING} && h.has_child.exists(c, {UNCHECKED}))"
    )
}

/// Whether a node has no criterion at all: no checkbox directly under it and
/// none under its Acceptance Criteria heading. A checkbox is the only type
/// that derives `checked` (ADR-094 §5), and on any other child it reads as
/// `null`, so a child that is either checked or unchecked is a checkbox.
pub(crate) fn has_no_criterion() -> String {
    format!(
        "!has(node.has_child) || (\
         !node.has_child.exists(c, c.checked == true || c.checked == false) && \
         !node.has_child.exists(h, {AC_HEADING} && \
         h.has_child.exists(c, c.checked == true || c.checked == false)))"
    )
}

/// Whether an issue is linked into the model: it is governed by at least one
/// spec.
const HAS_SPEC: &str = "has(node.spec) && size(node.spec) > 0";

/// One invariant rule that rejects a property change.
fn reject_change(
    name: &str,
    description: &str,
    node_type: &str,
    field: &str,
    conditions: serde_json::Value,
    action_description: &str,
    message: &str,
) -> serde_json::Value {
    json!({
        "name": name,
        "description": description,
        "class": "invariant",
        "trigger": {
            "type": "graph_event",
            "on": "property_changed",
            "select": { "target_type": node_type },
            "property_key": format!("{node_type}.{field}"),
        },
        "conditions": conditions,
        "actions": [{
            "action_type": "reject",
            "description": action_description,
            "params": { "message": message },
        }],
    })
}

/// `rule` fired when a node of its type is created instead of when its field
/// changes, under `name`: the same conditions read the node as it is created,
/// with the links the same create makes (ADR-060 §1).
fn on_creation(
    rule: &serde_json::Value,
    name: &str,
    description: &str,
    message: &str,
) -> serde_json::Value {
    let mut rule = rule.clone();
    rule["name"] = json!(name);
    rule["description"] = json!(description);
    let target_type = rule["trigger"]["select"]["target_type"].clone();
    rule["trigger"] = json!({
        "type": "graph_event",
        "on": "node_created",
        "select": { "target_type": target_type },
    });
    debug_assert_eq!(
        rule["actions"][0]["action_type"], "reject",
        "on_creation replaces the message of a rule whose first action is its reject"
    );
    rule["actions"][0]["params"]["message"] = json!(message);
    rule
}

/// Refuse to approve a spec that does not say how done is judged.
///
/// A spec's success criteria are its checkbox children (ADR-092 §2), or the
/// checkboxes under its Acceptance Criteria heading, so a spec with neither
/// has no criteria to approve.
pub fn spec_approval_rules() -> serde_json::Value {
    json!([reject_change(
        "reject-approving-a-spec-without-criteria",
        "Refuse to approve a spec that has no success criteria",
        "spec",
        "spec_status",
        json!([
            {
                "expr": "node.spec_status == 'approved'",
                "description": "The spec is being approved",
            },
            {
                "expr": has_no_criterion(),
                "description": "The spec has no checkbox child and none under an Acceptance Criteria heading",
            },
        ]),
        "Refuse the approval and say the spec needs success criteria first",
        "This spec cannot be approved until it has success criteria. Add each criterion as \
         a checkbox under an `## Acceptance Criteria` heading of the spec (or directly \
         under the spec), then approve it.",
    )])
}

/// Refuse to accept a decision that has no unfinished work linked to it.
///
/// `accepted` means agreed with work outstanding, so at least one issue linked
/// to the decision (its `issues` reverse edge) must be neither done nor
/// cancelled. Specs take no part: the condition reads directly linked issues
/// only. It fires on a status change and on a decision created already
/// accepted, where it reads the issues the same create links. It does not
/// fire on a link change, so unlinking the last issue of an accepted decision
/// is not caught.
pub fn decision_acceptance_rules() -> serde_json::Value {
    let change = reject_change(
        "reject-accepting-a-decision-without-open-work",
        "Refuse to accept a decision that has no unfinished issue linked to it",
        "decision",
        "decision_status",
        json!([
            {
                "expr": "node.decision_status == 'accepted'",
                "description": "The decision is being accepted",
            },
            {
                "expr":
                    "!has(node.issues) || !node.issues.exists(i, i.status != 'done' && i.status != 'cancelled')",
                "description": "No linked issue is open",
            },
        ]),
        "Refuse the change and say an issue must be linked first",
        "This decision cannot be accepted until an issue that carries it out is linked to it \
         and not finished. Link an issue to it (the issue's decisions link), then accept the \
         decision. A decision that is already built or a rule in force goes straight from \
         proposed to in_effect.",
    );
    let creation = on_creation(
        &change,
        "reject-creating-a-decision-accepted-without-open-work",
        "Refuse to create a decision as accepted when no unfinished issue is linked to it",
        "This decision was not created: it cannot be created as accepted unless an issue that \
         carries it out, and is not finished, is linked to it in the same create (the issue's \
         decisions link). Create it as proposed and accept it once the issue is linked, or \
         link the issue as you create it. A decision that is already built or a rule in \
         force is created as in_effect.",
    );
    json!([change, creation])
}

/// Refuse to put a decision in effect while a linked issue is open.
///
/// A decision with no linked issue may go from `proposed` straight to
/// `in_effect`: that is the path for a standing rule. It can go back to
/// `accepted` when more work is filed. Reads directly linked issues only, and
/// fires on a status change and on a decision created already in effect,
/// where it reads the issues the same create links. It does not fire on a
/// link change.
pub fn decision_in_effect_rules() -> serde_json::Value {
    let change = reject_change(
        "reject-putting-a-decision-in-effect-with-open-work",
        "Refuse to put a decision in effect while an issue linked to it is unfinished",
        "decision",
        "decision_status",
        json!([
            {
                "expr": "node.decision_status == 'in_effect'",
                "description": "The decision is being put in effect",
            },
            {
                "expr":
                    "has(node.issues) && node.issues.exists(i, i.status != 'done' && i.status != 'cancelled')",
                "description": "At least one linked issue is open",
            },
        ]),
        "Refuse the change and say the linked work must be finished first",
        "This decision cannot be put in effect while an issue linked to it is not finished. \
         Finish or cancel the issue, or unlink it, then set the decision in effect.",
    );
    let creation = on_creation(
        &change,
        "reject-creating-a-decision-in-effect-with-open-work",
        "Refuse to create a decision as in effect while an issue linked to it is unfinished",
        "This decision was not created: it cannot be created as in_effect while an issue \
         linked to it in the same create is not finished. Create it as accepted with that \
         issue linked, or finish the issue first.",
    );
    json!([change, creation])
}

/// Whether a node is linked to a software project. A plain project is not
/// enough: it carries no repository.
const OWN_SOFTWARE_PROJECT: &str =
    "has(node.project) && 'software-project' in node.project.type_chain";

/// Whether the node's direct parent is linked to a software project.
const PARENT_SOFTWARE_PROJECT: &str = "has(node.child_of) \
     && has(node.child_of.project) \
     && 'software-project' in node.child_of.project.type_chain";

/// Refuse to start an issue that no software project is linked to.
///
/// An issue is one change to one repository, and a software project is what
/// carries the repository. The issue satisfies the rule when it is linked to
/// a software project itself (the `project` reverse edge of the project's
/// `tasks` relationship), or its direct parent task is. A plain project does
/// not: it has no repository. Only one level up is read, so a sub-task of a
/// sub-task links the project itself or through its direct parent. Only
/// `in_progress` is guarded; a plain task is never checked, since the rule is
/// registered against `issue`.
///
/// The rule fires on a status change, not on creation: an issue created
/// already `in_progress` with no project is not refused.
pub fn issue_project_rules() -> serde_json::Value {
    json!([reject_change(
        "reject-starting-an-issue-without-a-software-project",
        "Refuse to start an issue that is linked to no software project, itself or through its \
         parent task",
        "issue",
        "status",
        json!([
            {
                "expr": "node.status == 'in_progress'",
                "description": "The issue is being started",
            },
            {
                "expr": format!("!({OWN_SOFTWARE_PROJECT}) && !({PARENT_SOFTWARE_PROJECT})"),
                "description":
                    "Neither the issue nor its direct parent task is linked to a software \
                     project",
            },
        ]),
        "Refuse the change and say which link is missing",
        "This issue was not started: it is not linked to a software project, and neither is \
         its parent task. A plain project does not count, and only the issue's own link or \
         its direct parent's is read (a sub-task of a sub-task links the project itself or \
         through its direct parent). Nothing was changed, so do not retry the same change. \
         Link the issue to a software project (add it to the project's `tasks`) or link its \
         parent task to one, then start it again. The link syncs to your other devices.",
    )])
}

/// Refuse to send an issue to review or merge before its pull request is
/// recorded.
///
/// An issue is delivered by one pull request, and its `pull_request` field
/// records which. The rule refuses a move to `in_review` or `ready_to_merge`
/// while the field is empty (never set, or cleared). It is registered against
/// `issue`, so a plain task is never checked. It fires on a status change, not
/// on creation: an issue created already `in_review` with no pull request is
/// not refused; moving it away and back is.
pub fn issue_pull_request_rules() -> serde_json::Value {
    json!([reject_change(
        "reject-reviewing-an-issue-without-a-pull-request",
        "Refuse to put an issue in review or ready to merge while no pull request is recorded",
        "issue",
        "status",
        json!([
            {
                "expr": "node.status == 'in_review' || node.status == 'ready_to_merge'",
                "description": "The issue is going to review or to merge",
            },
            {
                "expr": "!has(node.pull_request)",
                "description": "The issue's pull_request field is empty",
            },
        ]),
        "Refuse the change and say to record the pull request first",
        "This issue has no pull request recorded, so it cannot go to review or to merge. \
         Record the pull request on the issue first, with `nodespace node update <issue id> \
         --property 'pull_request={\"title\":\"<title>\",\"url\":\"<pull request URL>\"}'`, \
         then move the issue again. Nothing was changed, so \
         do not retry the same change.",
    )])
}

/// Assign an issue nobody holds to the person who starts it.
///
/// Starting an issue is the claim, and this records who holds it. The rule is
/// reactive: it runs after the status change is saved, so a change an
/// invariant rule refuses assigns nobody, and it runs only on the device where
/// the change was made, so a change applied from another device assigns
/// nobody here. It acts only while the issue has no assignee: `assignee` holds
/// one person and a second link would replace the first. It is registered
/// against `issue`, so a plain task is never assigned, and it fires on a
/// status change, not on creation.
///
/// The assignee is `{current_person.id}`, the person using this database
/// ([`crate::services::NodeService::current_person`]). With no person node at
/// all the action fails and the play is suspended on this device, leaving the
/// issue started.
pub fn issue_assignment_rules() -> serde_json::Value {
    json!([{
        "name": "assign-a-started-issue-to-the-current-person",
        "description": "Assign an issue to the person who starts it when nobody holds it",
        "class": "reactive",
        "trigger": {
            "type": "graph_event",
            "on": "property_changed",
            "select": { "target_type": "issue" },
            "property_key": "issue.status"
        },
        "conditions": [
            {
                "expr": "node.status == 'in_progress'",
                "description": "The issue has been started",
            },
            {
                "expr": "!has(node.assignee)",
                "description": "The issue has no assignee",
            },
        ],
        "actions": [{
            "action_type": "add_relationship",
            "description": "Make the current person the issue's assignee",
            "params": {
                "source_id": "{current_person.id}",
                "relationship_type": "tasks",
                "target_id": "{trigger.node.id}"
            }
        }]
    }])
}

/// Refuse to start an issue whose spec is not approved.
///
/// An issue that links at least one spec cannot move to `in_progress` until
/// one of them has `spec_status` `approved` (ADR-097 §1). An issue that links
/// no spec is ordinary work and is not touched (ADR-097 §6); a plain task
/// links no spec at all.
///
/// Only the moves that put the work back in hand are guarded: `in_progress`,
/// which claims it (ADR-097 §2), and `changes_requested`, which sends it back
/// from review. An issue is not re-checked when it later moves to review or
/// done. An issue in review whose spec is no longer approved (superseded, or
/// sent back to draft) therefore cannot be sent back until a spec is approved
/// again: its reviewer is held by the same rule that held its author.
///
/// The `spec_status` read is `has()`-guarded: a spec that has none is not
/// approved, and a missing key would otherwise fail the condition and allow.
/// The last condition reads `node.spec` unguarded because conditions are
/// checked in order, and the one before it has established the link.
pub fn task_spec_rules() -> serde_json::Value {
    json!([reject_change(
        "reject-starting-an-issue-whose-spec-is-not-approved",
        "Refuse to start an issue that links a spec while none of its specs is approved",
        "issue",
        "status",
        json!([
            {
                "expr": "node.status == 'in_progress' || node.status == 'changes_requested'",
                "description": "The issue is being started or sent back from review",
            },
            {
                "expr": HAS_SPEC,
                "description": "The issue links at least one spec",
            },
            {
                "expr":
                    "!node.spec.exists(s, has(s.spec_status) && s.spec_status == 'approved')",
                "description": "None of the issue's specs is approved",
            },
        ]),
        "Refuse the change and say the issue's spec must be approved first",
        "This issue was not started: it links a spec, and none of its specs is approved. \
         Nothing was changed, so do not retry the same change. Follow the Writing a Spec \
         skill: read the spec with `nodespace node get <spec-id>`, ask the user to approve \
         it, and start the issue again once it is approved.",
    )])
}

/// Refuse to mark a task `needs_input` when it names nobody in `waiting_on`.
///
/// Applies to every task and subtype (`issue` included), on both status changes
/// and creation. Taking `needs_input` is not starting the work: an unapproved
/// spec or an unfinished blocker does not block it, and naming nobody in
/// `waiting_on` is the one reason the move is refused
/// ([Waiting on a person is a task status](nodespace://c9c30620-1bd3-4c01-a13e-6785681e8d4b)).
pub fn task_needs_input_rules() -> serde_json::Value {
    let change = reject_change(
        "reject-needs-input-without-waiting-on",
        "Refuse to move a task to needs_input while it names nobody in waiting_on",
        "task",
        "status",
        json!([
            {
                "expr": "node.status == 'needs_input'",
                "description": "The task is being moved to needs_input",
            },
            {
                "expr": "!has(node.waiting_on)",
                "description": "The task names nobody in waiting_on",
            },
        ]),
        "Refuse the change and say to link waiting_on to a person first",
        "This task cannot take needs_input without naming who owes the answer. Link the \
         task to a person with waiting_on first, then move it to needs_input. Nothing was \
         changed, so do not retry the same change.",
    );
    let creation = on_creation(
        &change,
        "reject-creating-a-task-in-needs-input-without-waiting-on",
        "Refuse to create a task in needs_input when it names nobody in waiting_on",
        "This task was not created: it cannot be created in needs_input unless a person is \
         linked through waiting_on in the same create. Create it as open and link waiting_on \
         first, or link waiting_on as you create it.",
    );
    json!([change, creation])
}

/// Refuse to start a task while something blocking it is unfinished.
///
/// Applies to every task, with or without a spec. Uses the
/// `blocked_by` reverse edge of the task schema's `blocks` declaration. A
/// cancelled blocker no longer blocks. The move to `in_review` is guarded
/// like the move to `in_progress` (ADR-092 §5); a blocked task may sit in
/// `open`, and may be cancelled.
pub fn task_blockers_rules() -> serde_json::Value {
    json!([reject_change(
        "reject-starting-a-blocked-task",
        "Refuse to start a task, or put it in review, while a task blocking it is unfinished",
        "task",
        "status",
        json!([
            {
                "expr": "node.status == 'in_progress' || node.status == 'in_review'",
                "description": "The task is being started or put in review",
            },
            {
                "expr": "node.blocked_by.exists(b, b.status != 'done' && b.status != 'cancelled')",
                "description": "At least one blocking task is neither done nor cancelled",
            },
        ]),
        "Refuse the change and say the blocking task must be finished first",
        "This task is blocked by a task that is not finished yet. Finish or cancel the \
         blocking task first, or remove the blocks relationship if it no longer applies.",
    )])
}

/// Refuse to finish an issue whose checklist is incomplete.
///
/// An issue's acceptance criteria are its checkbox children (ADR-092 §2) and
/// the checkboxes under its Acceptance Criteria heading ([`AC_HEADING`]). Both
/// rules are registered against `issue`, so they also hold a type that extends
/// it (ADR-078), and a plain task is never checked: a task is a to-do, and it
/// can be marked done with a box unchecked or with no checklist. Two rules:
///
/// - An issue with an unchecked criterion cannot be done.
/// - An issue linked to a spec cannot be done with no criterion at all. An
///   issue linked to no spec needs none.
pub fn issue_criteria_rules() -> serde_json::Value {
    json!([
        reject_change(
            "reject-done-with-an-unchecked-criterion",
            "Refuse to mark an issue done while an item of its checklist is unchecked",
            "issue",
            "status",
            json!([
                {
                    "expr": "node.status == 'done'",
                    "description": "The issue is being marked done",
                },
                {
                    "expr": has_unchecked_criterion(),
                    "description": "A checkbox directly under the issue, or under its Acceptance Criteria heading, is not checked",
                },
            ]),
            "Refuse the change and say the checklist must be completed first",
            "This issue cannot be marked done while its checklist has an unchecked item, directly \
             under the issue or under its `## Acceptance Criteria` heading. Check each item once \
             it is met, or remove an item that no longer applies.",
        ),
        reject_change(
            "reject-done-without-criteria",
            "Refuse to mark an issue under a spec done when it has no checklist",
            "issue",
            "status",
            json!([
                {
                    "expr": "node.status == 'done'",
                    "description": "The issue is being marked done",
                },
                {
                    "expr": HAS_SPEC,
                    "description": "The issue is linked to a spec",
                },
                {
                    "expr": has_no_criterion(),
                    "description": "The issue has no checkbox child and none under an Acceptance Criteria heading",
                },
            ]),
            "Refuse the change and say the issue needs a checklist first",
            "This issue is linked to a spec, so it cannot be marked done without \
             acceptance criteria. Add each criterion as a checkbox under an `## Acceptance \
             Criteria` heading of the issue (or directly under it) and check it once it is \
             met.",
        ),
    ])
}

/// A header whose text is `Review Findings`, at any level and in any letter
/// case (`## Review Findings`). A review writes its findings under it, apart
/// from the issue's Acceptance Criteria heading, where its requirements sit.
/// The words are part of the Play, as with [`AC_HEADING`].
pub(crate) const FINDINGS_HEADING: &str = concat!(
    "'header' in h.type_chain && ",
    r"h.content.matches('(?i)^#+\\s*review findings\\s*$')"
);

// A finding is a checkbox under the issue's Review Findings heading
// ([`FINDINGS_HEADING`]) whose text opens with `Finding (` after its `- [ ] `
// or `- [x] ` marker (ADR-092 §8), so a checklist item that merely mentions a
// finding is not one. A decision is one of the three tokens
// `Decision: fix.`, `Decision: defer.` and `Decision: reject.`. The issue
// criteria rule does not read that heading, so the findings rule guards
// `done` itself.

/// Whether an issue has a finding under its Review Findings heading that
/// satisfies `condition`, a CEL expression over the finding `c`.
fn has_finding(condition: &str) -> String {
    format!(
        "has(node.has_child) && node.has_child.exists(h, {FINDINGS_HEADING} && \
         h.has_child.exists(c, {condition}))"
    )
}

/// Whether an issue has a finding with no decision: one whose text has none
/// of the three decision tokens.
fn has_undecided_finding() -> String {
    has_finding(
        "(c.content.startsWith('- [ ] Finding (') || c.content.startsWith('- [x] Finding (')) \
         && !c.content.contains('Decision: fix.') && !c.content.contains('Decision: defer.') \
         && !c.content.contains('Decision: reject.')",
    )
}

/// Whether an issue has a finding decided "fix" that is still unchecked.
fn has_open_fix() -> String {
    has_finding("c.content.startsWith('- [ ] Finding (') && c.content.contains('Decision: fix.')")
}

/// Whether an issue has an unchecked finding, whatever its decision. A
/// finding decided defer or reject is checked when it is decided.
fn has_unchecked_finding() -> String {
    has_finding("c.content.startsWith('- [ ] Finding (')")
}

/// Keep the findings of a review honest as an issue moves through it.
///
/// Written against `issue`: `changes_requested` and `ready_to_merge` are its
/// own statuses (ADR-098 §6), which a rule against `task` reads as
/// `in_progress` and `in_review`. A plain task is therefore never checked.
///
/// - **No finding without a decision leaves review.** The moves out of
///   `in_review` (to `changes_requested` or `ready_to_merge`), and the move to
///   `done`, are refused while a finding has no decision.
/// - **No open fix goes back to review or on to merge.** The moves to
///   `in_review` and to `ready_to_merge` are refused while a finding decided
///   "fix" is unchecked. The move to `changes_requested` is what carries open
///   fixes, so it is not refused.
/// - **No unchecked finding is finished.** The move to `done` is refused
///   while any finding is unchecked. The issue criteria rule does not read
///   the Review Findings heading, so this rule is what holds it.
pub fn issue_findings_rules() -> serde_json::Value {
    json!([
        reject_change(
            "reject-leaving-review-with-an-undecided-finding",
            "Refuse to send an issue back, pass it or finish it while a finding of its review \
             has no decision",
            "issue",
            "status",
            json!([
                {
                    "expr":
                        "node.status == 'changes_requested' || node.status == 'ready_to_merge' \
                         || node.status == 'done'",
                    "description": "The issue is leaving review: sent back, passed, or finished",
                },
                {
                    "expr": has_undecided_finding(),
                    "description": "A finding under the Review Findings heading has no decision",
                },
            ]),
            "Refuse the change and say each finding needs a decision and a reason",
            "This issue has a finding with no decision, so it cannot leave review. Add \
             `Decision: fix.`, `Decision: defer.` or `Decision: reject.` and a `Reason:` to the \
             text of each finding that has none, then move the issue again. Follow the \
             Reviewing an Issue skill.",
        ),
        reject_change(
            "reject-resubmitting-an-issue-with-an-open-fix",
            "Refuse to put an issue back in review or pass it while a finding decided fix is \
             unchecked",
            "issue",
            "status",
            json!([
                {
                    "expr": "node.status == 'in_review' || node.status == 'ready_to_merge'",
                    "description": "The issue is going back to review or on to merge",
                },
                {
                    "expr": has_open_fix(),
                    "description": "A finding decided fix is still unchecked",
                },
            ]),
            "Refuse the change and say the finding must be fixed and checked first, with what shows it fixed in a comment on it",
            "This issue has a finding decided fix that is not checked, so it cannot go back to \
             review or on to merge. Fix it, check it with what shows it fixed posted as a \
             comment on it, then move the issue again. Follow the Addressing Review Findings skill.",
        ),
        reject_change(
            "reject-finishing-an-issue-with-an-unchecked-finding",
            "Refuse to mark an issue done while a finding of its review is unchecked",
            "issue",
            "status",
            json!([
                {
                    "expr": "node.status == 'done'",
                    "description": "The issue is being marked done",
                },
                {
                    "expr": has_unchecked_finding(),
                    "description": "A finding under the Review Findings heading is unchecked",
                },
            ]),
            "Refuse the change and say every finding must be settled first, a fix shown in a comment on it",
            "This issue has an unchecked finding under its `## Review Findings` heading, so it \
             cannot be marked done. Fix a finding decided fix and check it with what shows it \
             fixed posted as a comment on it; a finding decided defer or reject is checked when it is \
             decided. Follow the Addressing Review Findings skill.",
        ),
    ])
}

/// The fields a superseded node may no longer change, per type, beside its
/// status field. A decision's status is its only field.
const LOCKED_FIELDS: [(&str, &str, &[&str]); 2] = [
    ("spec", "spec_status", &["objective", "boundaries"]),
    ("decision", "decision_status", &[]),
];

/// Freeze a superseded spec or decision.
///
/// One rule per field, because a trigger names one property. The field rules
/// do not trigger on the status field itself: the change INTO `superseded`
/// must pass, and a rule reading post-write state cannot tell that change
/// from an edit made afterwards. The change back OUT of `superseded` is
/// rejected separately, from the old value, or the lock would be one status
/// flip away from not being a lock.
pub fn superseded_lock_rules() -> serde_json::Value {
    let mut rules = Vec::new();
    for (node_type, status_field, fields) in LOCKED_FIELDS {
        for field in fields {
            rules.push(reject_change(
                &format!("lock-superseded-{node_type}-{field}"),
                &format!("Refuse a change to a superseded {node_type}'s {field}"),
                node_type,
                field,
                json!([{
                    "expr": format!("node.{status_field} == 'superseded'"),
                    "description": format!("The {node_type} is superseded"),
                }]),
                &format!("Refuse the change and say a superseded {node_type}'s {field} is locked"),
                // Names the field, which also keeps each rule's action list
                // distinct: byte-identical actions in one play derive the
                // same rule identity and are refused.
                &format!(
                    "This {node_type} is superseded, so its {field} is locked as the record of \
                     what was agreed. Create a new {node_type} for the revised version instead \
                     of editing this one."
                ),
            ));
        }
        rules.push(reject_change(
            &format!("lock-superseded-{node_type}-status"),
            &format!("Refuse to move a superseded {node_type} to another status"),
            node_type,
            status_field,
            json!([
                {
                    "expr": "trigger.property.old_value == 'superseded'",
                    "description": format!("The {node_type} was superseded before this change"),
                },
                {
                    // Clearing the status leaves it with none, which reads
                    // as the default: that is leaving `superseded` too.
                    "expr": format!(
                        "!has(node.{status_field}) || node.{status_field} != 'superseded'"
                    ),
                    "description": "The change leaves it with another status, or with none",
                },
            ]),
            &format!("Refuse the change and say a superseded {node_type} cannot be reinstated"),
            &format!(
                "A superseded {node_type} cannot be reinstated. Create a new {node_type} instead."
            ),
        ));
    }
    serde_json::Value::Array(rules)
}

/// Every Play that ships with the product: the core play seed table.
pub fn core_play_templates() -> Vec<NodeTemplate> {
    vec![
        parent_task_completion_play(),
        seeded_play(
            SPEC_APPROVAL_PLAY_ID,
            "Require success criteria before approving a spec",
            "Rejects approving a spec that has no checkbox child and none under its Acceptance \
             Criteria heading. A spec's success criteria are the checkboxes directly under it \
             and those under a heading named Acceptance Criteria or AC.",
            spec_approval_rules(),
        ),
        seeded_play(
            TASK_BLOCKERS_PLAY_ID,
            "Block starting a task that is blocked",
            "Rejects moving a task to in_progress or in_review while a task it is blocked by \
             is neither done nor cancelled. Applies to every task.",
            task_blockers_rules(),
        ),
        seeded_play(
            ISSUE_CRITERIA_PLAY_ID,
            "Require a completed checklist before finishing an issue",
            "Rejects marking an issue done while a checkbox directly under it, or under its \
             Acceptance Criteria (or AC) heading, is unchecked, and rejects marking an issue \
             that is linked to a spec done when it has no checkbox in either place. \
             A checkbox under any other heading is not counted. An issue with no spec and \
             no checklist is never checked, and a plain task is never checked.",
            issue_criteria_rules(),
        ),
        seeded_play(
            SUPERSEDED_LOCK_PLAY_ID,
            "Lock superseded specs and decisions",
            "Rejects edits to the fields of a superseded spec or decision, and rejects \
             moving it back out of superseded. A revision is a new node, so anything that \
             referenced the old one still reads what it was built against.",
            superseded_lock_rules(),
        ),
        seeded_play(
            TASK_SPEC_PLAY_ID,
            "Require an issue's spec to be approved before starting it",
            "Rejects moving an issue to in_progress when it is linked to a spec and none of \
             its specs is approved. An issue linked to no spec is never checked.",
            task_spec_rules(),
        ),
        seeded_play(
            ISSUE_FINDINGS_PLAY_ID,
            "Require every finding to be decided and fixed before an issue moves on",
            "Rejects moving an issue to changes_requested, ready_to_merge or done while a \
             finding of its review has no decision, rejects moving it to in_review or \
             ready_to_merge while a finding decided fix is unchecked, and rejects moving it to \
             done while any finding is unchecked. A finding is a checkbox under the issue's \
             Review Findings heading whose text opens with Finding. A plain task is never \
             checked.",
            issue_findings_rules(),
        ),
        seeded_play(
            DECISION_ACCEPTANCE_PLAY_ID,
            "Require a linked open issue before accepting a decision",
            "Rejects accepting a decision, or creating one as accepted, unless at least one \
             issue linked to it is neither done nor cancelled. Reads directly linked issues \
             only, including those the create links.",
            decision_acceptance_rules(),
        ),
        seeded_play(
            DECISION_IN_EFFECT_PLAY_ID,
            "Require linked issues to be finished before a decision is in effect",
            "Rejects putting a decision in effect, or creating one as in effect, while an \
             issue linked to it is open. A decision with no linked issue may go straight from \
             proposed to in_effect, or be created in effect.",
            decision_in_effect_rules(),
        ),
        seeded_play(
            ISSUE_PROJECT_PLAY_ID,
            "Require a repository before an issue is started",
            "Rejects moving an issue to in_progress unless the issue, or its parent task, is \
             linked to a software project. A plain project does not count. A plain task is \
             never checked.",
            issue_project_rules(),
        ),
        seeded_play(
            ISSUE_PULL_REQUEST_PLAY_ID,
            "Require a pull request before an issue is reviewed",
            "Rejects moving an issue to in_review or ready_to_merge while its pull_request \
             field is empty. A plain task is never checked.",
            issue_pull_request_rules(),
        ),
        seeded_play_switched(
            ISSUE_ASSIGNMENT_PLAY_ID,
            "Issue assignee on start",
            "When an issue with no assignee is moved to in_progress, makes the current person \
             its assignee. An issue that already has an assignee keeps it, and a plain task is \
             never assigned. Runs only for changes made on this device. Shipped switched off.",
            issue_assignment_rules(),
            false,
        ),
        seeded_play(
            TASK_NEEDS_INPUT_PLAY_ID,
            "Require a person to wait on before a task needs input",
            "Rejects moving a task to needs_input, or creating one in needs_input, while it \
             names nobody in waiting_on. Applies to every task and issue.",
            task_needs_input_rules(),
        ),
    ]
}

/// Reconcile the core Plays with their seed table.
///
/// Runs on every open, through the reconciliation every seeded kind uses
/// ([`NodeService::seed_nodes_from_templates`]): a missing Play is created
/// under its fixed id, a shipped change replaces a Play nobody edited, and a
/// Play the user edited or switched off is never overwritten.
pub async fn seed_core_plays(service: &NodeService) -> Result<(), NodeServiceError> {
    let mut groups = Vec::new();
    for template in core_play_templates() {
        let nodes = prepare_nodes_from_template(&template).map_err(|e| {
            NodeServiceError::invalid_update(format!(
                "core play '{}' does not expand: {e}",
                template.title
            ))
        })?;
        groups.push(nodes);
    }
    service.seed_nodes_from_templates(groups).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playbook::types::parse_rules_from_properties;

    #[test]
    fn the_shipped_rules_parse() {
        for (rules, count) in [
            (parent_task_completion_rules(), 1),
            (spec_approval_rules(), 1),
            (decision_acceptance_rules(), 2),
            (decision_in_effect_rules(), 2),
            (issue_project_rules(), 1),
            (issue_pull_request_rules(), 1),
            (task_blockers_rules(), 1),
            (issue_criteria_rules(), 2),
            // Two fields and a status for a spec, and a
            // status for a decision.
            (superseded_lock_rules(), 4),
            (task_spec_rules(), 1),
            (issue_findings_rules(), 3),
            (issue_assignment_rules(), 1),
            (task_needs_input_rules(), 2),
        ] {
            let props = json!({ "play": { "rules": rules } });
            let rules = parse_rules_from_properties(&props).expect("shipped rules must parse");
            assert_eq!(rules.len(), count);
        }
    }

    /// The evidence that a finding is fixed is a comment on its checkbox, as
    /// the shipped Addressing Review Findings skill posts it: a refusal that
    /// tells the agent how to check a finding says so, and never sends it to
    /// write the evidence under the finding.
    #[test]
    fn the_findings_refusals_put_the_evidence_in_a_comment() {
        let rules = issue_findings_rules();
        for name in [
            "reject-resubmitting-an-issue-with-an-open-fix",
            "reject-finishing-an-issue-with-an-unchecked-finding",
        ] {
            let rule = rules
                .as_array()
                .unwrap()
                .iter()
                .find(|rule| rule["name"] == name)
                .unwrap_or_else(|| panic!("no rule {name}"));
            let message = rule["actions"][0]["params"]["message"].as_str().unwrap();
            assert!(
                message.contains("posted as a comment on it"),
                "{name}: {message}"
            );
            assert!(!message.contains("written under it"), "{name}: {message}");
        }
    }

    /// ADR-060 §2: an invariant must be non-chaining, and this rule chains by
    /// construction. Declaring it invariant would be rejected at save time.
    #[test]
    fn the_rollup_rule_is_reactive() {
        let rules = parent_task_completion_rules();
        assert_eq!(
            rules[0]["class"], "reactive",
            "the rollup chains, so it cannot be an invariant"
        );
    }

    /// The assignment play ships switched off, and every other core play on.
    #[test]
    fn only_the_assignment_play_is_seeded_off() {
        for play in core_play_templates() {
            assert_eq!(
                play.root_properties["enabled"],
                play.id != ISSUE_ASSIGNMENT_PLAY_ID,
                "{}",
                play.id
            );
        }
    }

    /// The assignment rule runs after the save, acts only on an issue nobody
    /// holds, and names the current person as the assignee.
    #[test]
    fn the_assignment_rule_is_reactive_and_never_replaces_an_assignee() {
        let rule = &issue_assignment_rules()[0];
        assert_eq!(rule["class"], "reactive");
        assert_eq!(rule["trigger"]["select"]["target_type"], "issue");
        let exprs: Vec<&str> = rule["conditions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["expr"].as_str().unwrap())
            .collect();
        assert!(exprs.contains(&"!has(node.assignee)"), "{exprs:?}");
        assert_eq!(
            rule["actions"][0]["params"]["source_id"],
            "{current_person.id}"
        );
    }

    /// Each seeded node must carry its own shipped default, or ADR-060 §8's
    /// reset has nothing to restore from.
    #[test]
    fn every_seeded_play_carries_its_default_rules() {
        for play in core_play_templates() {
            assert!(
                crate::models::PlayFields::seeded_in(&play.root_properties),
                "{}: a core Play must be marked as seeded",
                play.id
            );
            assert_eq!(
                play.root_properties["_seed"]["default_rules"], play.root_properties["rules"],
                "{}: the stored default must match the shipped rules",
                play.id
            );
        }
    }

    /// The spec and decision rules veto a write, which only an
    /// invariant can do: a reject on a reactive rule is refused at save time.
    #[test]
    fn every_model_rule_is_an_invariant_reject() {
        for play in core_play_templates() {
            if play.id == PARENT_TASK_COMPLETION_PLAY_ID || play.id == ISSUE_ASSIGNMENT_PLAY_ID {
                continue;
            }
            for rule in play.root_properties["rules"].as_array().expect("rules") {
                assert_eq!(rule["class"], "invariant", "{}", rule["name"]);
                assert_eq!(rule["actions"][0]["action_type"], "reject");
            }
        }
    }

    /// The lock must never check its own status field against post-write
    /// state alone, or the move INTO superseded would be rejected.
    #[test]
    fn the_status_rules_of_the_lock_read_the_old_value() {
        let rules = superseded_lock_rules();
        let mut status_rules = 0;
        for rule in rules.as_array().unwrap() {
            let key = rule["trigger"]["property_key"].as_str().unwrap();
            if key.ends_with("_status") {
                status_rules += 1;
                assert!(
                    rule["conditions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|c| c["expr"].as_str().unwrap().contains("old_value")),
                    "{key}: a post-write-only check would reject superseding itself"
                );
            }
        }
        assert_eq!(status_rules, 2, "one status rule per locked type");
    }

    /// The lock covers every field the two schemas declare: a field added
    /// to one of them without a lock rule fails here.
    #[test]
    fn the_lock_covers_every_field_of_the_two_types() {
        let schemas = crate::models::core_schemas::get_core_schemas();
        let locked: std::collections::HashSet<String> = superseded_lock_rules()
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| {
                rule["trigger"]["property_key"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        for (node_type, _, _) in LOCKED_FIELDS {
            let schema = schemas
                .iter()
                .find(|s| s.envelope.id == node_type)
                .unwrap_or_else(|| panic!("{node_type} is a core schema"));
            for field in &schema.fields {
                let key = format!("{node_type}.{}", field.name);
                assert!(locked.contains(&key), "{key} is not locked");
            }
        }
    }

    /// The blocker rule guards the move to `in_review` as well as
    /// `in_progress` (ADR-092 §5).
    #[test]
    fn starting_rules_guard_in_review_too() {
        let rules = task_blockers_rules();
        let expr = rules[0]["conditions"][0]["expr"].as_str().unwrap();
        assert!(expr.contains("'in_progress'"), "{expr}");
        assert!(expr.contains("'in_review'"), "{expr}");
    }

    /// The spec rule guards only the move that claims the work, applies only
    /// to a task that links a spec, and tells the agent what to do next
    /// (ADR-097 §1, §6, §8).
    #[test]
    fn the_spec_rule_guards_starting_a_task_that_links_a_spec_and_names_the_next_step() {
        let rules = task_spec_rules();
        let rule = &rules[0];
        let conditions = rule["conditions"].as_array().unwrap();
        let exprs: Vec<&str> = conditions
            .iter()
            .map(|c| c["expr"].as_str().unwrap())
            .collect();
        assert_eq!(exprs.len(), 3);
        assert!(exprs[0].contains("'in_progress'"));
        assert!(!exprs[0].contains("'in_review'"), "{}", exprs[0]);
        assert!(exprs[1].contains("has(node.spec)"), "{}", exprs[1]);
        assert!(exprs[2].contains("'approved'"));

        let message = rule["actions"][0]["params"]["message"].as_str().unwrap();
        assert!(message.contains("Writing a Spec"), "names the skill");
        assert!(message.contains("nodespace "), "names a nodespace command");
        assert!(message.contains("do not retry"), "says not to retry");
        assert!(message.contains("ask the user to approve"), "{message}");
        assert!(
            !message.contains("node update"),
            "names no marker: {message}"
        );
    }

    /// Every core play ships a description on each rule, condition and action
    /// (ADR-090 §1), in its live rules and in its reset target alike.
    #[test]
    fn every_core_play_describes_its_rules_conditions_and_actions() {
        for play in core_play_templates() {
            for rules in [
                &play.root_properties["rules"],
                &play.root_properties["_seed"]["default_rules"],
            ] {
                let rules = parse_rules_from_properties(&json!({ "rules": rules }))
                    .unwrap_or_else(|e| panic!("{}: {e}", play.id));
                assert!(!rules.is_empty(), "{} has no rules", play.id);
                if let Err(errors) = crate::playbook::descriptions::check_descriptions(&rules, None)
                {
                    panic!("{}: {errors:?}", play.id);
                }
            }
        }
    }

    /// An id is load-bearing for cross-device rule ordering (ADR-060 §5), so
    /// none may drift.
    #[test]
    fn the_play_ids_are_stable_and_distinct() {
        assert_eq!(
            parent_task_completion_play().id,
            PARENT_TASK_COMPLETION_PLAY_ID
        );
        assert_eq!(
            CORE_PLAY_IDS,
            [
                "5dc9b580-8840-4d02-b89d-9aa16ac552fd",
                "3d139d11-c3b7-42d5-b638-f2a2b41e1674",
                "d9ea23d8-9e20-4cfa-9abe-6c86f2164765",
                "95796b4d-f078-44f8-807b-8a2e92167a2d",
                "54159daf-f37d-47f9-a337-bf644d1f0db2",
                "c4a8e1b6-2f73-4d95-a0b8-7e5d3c91f2a4",
                "b2f6a0d4-7c19-4e8a-95d3-1a4c8e6f7b20",
                "9fa3608f-d872-4dff-b721-0c984c00d29c",
                "1da5e58f-64e4-414e-ab36-029da3931b09",
                "e7c3b95a-4d12-4a68-b0f4-6a1d9c2e8f35",
                "68127907-e726-4e81-81bb-446c6565e03c",
                "89fb15bf-3d72-4df6-a718-8f733221c5a5",
                "7f4e9c21-8b3d-4a65-9e12-5c3a8d1f4b06",
            ]
        );
        let unique: std::collections::HashSet<_> = CORE_PLAY_IDS.iter().collect();
        assert_eq!(unique.len(), CORE_PLAY_IDS.len());
    }

    /// The id table names exactly the plays that are seeded, in order, and
    /// each is a UUID: no play id is a slug.
    #[test]
    fn the_id_table_matches_the_seeded_plays() {
        let seeded: Vec<String> = core_play_templates()
            .into_iter()
            .map(|play| play.id)
            .collect();
        assert_eq!(seeded, CORE_PLAY_IDS);
        for id in CORE_PLAY_IDS {
            assert!(uuid::Uuid::parse_str(id).is_ok(), "{id} is not a UUID");
        }
    }

    mod integration {
        use super::*;
        use crate::db::SqliteStore;
        use crate::models::NodeUpdate;
        use std::sync::Arc;
        use tempfile::TempDir;

        async fn create_test_service() -> (Arc<NodeService>, TempDir) {
            let temp_dir = TempDir::new().unwrap();
            let db_path = temp_dir.path().join("test.db");
            let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
            let node_service = Arc::new(NodeService::new(&mut store).await.unwrap());
            (node_service, temp_dir)
        }

        /// Seeding never overwrites an existing Play node, so a user's edits to
        /// a core Play survive the next open.
        #[tokio::test]
        async fn re_seeding_keeps_an_existing_plays_edits() {
            let (service, _temp) = create_test_service().await;

            let existing = service
                .get_node(PARENT_TASK_COMPLETION_PLAY_ID)
                .await
                .unwrap()
                .expect("the core Play is seeded");
            service
                .update_node(
                    PARENT_TASK_COMPLETION_PLAY_ID,
                    existing.version,
                    NodeUpdate::default().with_properties(json!({
                        "description": "A description the user wrote."
                    })),
                )
                .await
                .unwrap();

            seed_core_plays(&service).await.unwrap();

            let stored = service
                .get_node(PARENT_TASK_COMPLETION_PLAY_ID)
                .await
                .unwrap()
                .unwrap();
            // A persisted Play keeps its properties under the `play` namespace.
            assert_eq!(
                stored.properties["play"]["description"],
                "A description the user wrote."
            );
        }
    }
}
