//! The seeded skills and tools: one table row per built-in.
//!
//! [`SKILL_SEEDS`] is the built-in skill table. A row holds the skill's fixed
//! id, its retrieval and dispatch config, and its guidance as a plain
//! Markdown file under `seeds/skills/`. [`seed_skill_nodes`] turns the rows
//! into [`NodeTemplate`]s; use
//! [`nodespace_core::markdown::prepare_nodes_from_template`] to expand one
//! into the nodes `NodeService::seed_nodes_from_templates` reconciles.
//!
//! A skill body is read by two audiences: the in-app local agent, and an
//! agent outside the app that fetches it with `nodespace skill find`. The
//! body states its procedure in words both can follow, opens with that
//! procedure rather than a heading, and includes a rule by id wherever a step
//! has to name how it is done: `<!-- include: find-then-act -->`. A rule's
//! text lives in `seeds/rules/` (see [`crate::skill_rules`]), once per
//! audience, so the local agent reads a tool name where the outside agent
//! reads a CLI command, and two skills that carry the same rule cannot drift
//! apart.
//!
//! Skill discovery is LLM-orchestrated through the `search_skills` tool
//! exposed by [`crate::local_agent::tools`]; nothing here routes a turn.
//!
//! Tool nodes (`tool-native`) bridge graph storage to deterministic Rust
//! handlers. Tools stay defined in Rust, each bound to a handler with a typed
//! parameter schema; [`seed_tool_nodes`] seeds one node per
//! [`crate::local_agent::tools::Tool`], under that tool's fixed id.

use crate::skill_rules::{resolve_includes, RuleForm};
use nodespace_core::markdown::{NodeTemplate, SeedTier};
use nodespace_core::models::{
    CoreNodeType, SkillFields, SkillRole, SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED,
};
use nodespace_core::services::query_service::core_queries::{
    AWAITING_REVIEW_QUERY_ID, CHANGES_REQUESTED_QUERY_ID, DECISIONS_BY_STATUS_QUERY_ID,
    READY_TO_MERGE_QUERY_ID, SPECS_BY_STATUS_QUERY_ID,
};
use nodespace_core::services::{NodeService, NodeServiceError, ShippedLinks};
use std::collections::HashMap;

/// The Play Authoring skill's fixed id. A chat opened to edit a play pins it
/// (ADR-090 §3).
pub const PLAY_AUTHORING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0c";

/// The Implementing an Issue skill's fixed id: the procedure for doing an
/// issue, found by what it is for.
pub const IMPLEMENTING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c10";

/// The Reviewing an Issue skill's fixed id: the procedure of the "Awaiting
/// review" queue.
pub const REVIEWING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c11";

/// The Addressing Review Findings skill's fixed id: the procedure of the
/// "Changes requested" queue.
pub const ADDRESSING_REVIEW_FINDINGS_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1a";

/// The Asking the User skill's fixed id: the procedures that write a spec and
/// its issues name it.
pub const ASKING_THE_USER_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c15";

/// The Explaining skill's fixed id: Asking the User names it.
pub const EXPLAINING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c16";

/// The Creating an Issue skill's fixed id: the procedure for an issue
/// created outside a spec.
pub const CREATING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c17";

/// The Editing an Issue skill's fixed id: the procedure for changing an
/// issue that is already filed.
pub const EDITING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c22";

/// The Answering a Question skill's fixed id: the procedure for a question
/// put to the user.
pub const ANSWERING_A_QUESTION_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c18";

/// The Building and Changing a View skill's fixed id. A chat opened on a saved
/// query pins it (ADR-100 §6).
pub const QUERY_BUILDING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c19";

/// The Understanding and Changing a Type skill's fixed id. A chat opened on a
/// schema pins it (ADR-100 §5).
pub const SCHEMA_CHANGING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1b";

/// One built-in skill, as its table row.
#[derive(Debug, Clone, Copy)]
pub struct SkillSeed {
    /// The skill node's fixed id.
    pub id: &'static str,
    /// The skill's name, embedded for retrieval with its `use_for`.
    pub title: &'static str,
    /// What the skill is for. Only words for what the skill DOES: an
    /// embedding has no negation.
    pub use_for: &'static str,
    /// Tools a turn that selects this skill may call.
    pub tools: &'static [&'static str],
    /// ReAct iteration budget for the skill.
    pub max_iterations: u32,
    /// What the skill is not for, scored against the query separately.
    pub not_for: Option<&'static str>,
    /// The schemas the skill is about, by id: each gets an `applies_to` link
    /// from the skill ([`link_seeded_skills`]). Empty for a skill that is
    /// generic across every type.
    pub applies_to: &'static [&'static str],
    /// The schemas, among [`Self::applies_to`], whose link carries the
    /// `offered` mark: a request that brings one into play offers the skill
    /// even when its own text does not match the request
    /// (nodespace://915b668f-932b-488b-bb2f-9f37a2b910f7). The spec "Types
    /// bring their marked skills" lists which shipped links are marked.
    pub offered_for: &'static [&'static str],
    /// The seeded nodes the skill is handed over with, by id: each gets an
    /// `attached_to` link from the skill ([`link_seeded_skills`]). A
    /// procedure names the saved queries that are its queues (ADR-094 §3).
    pub attached_to: &'static [&'static str],
    /// The lane skill search ranks the skill in (ADR-038). The eight workflow
    /// procedures are `Procedure`; every other built-in is `Tool`.
    pub role: SkillRole,
    /// The guidance, as plain Markdown with rule includes.
    pub body: &'static str,
}

impl SkillSeed {
    /// The seed this row installs, with its rule includes resolved for the
    /// local agent.
    pub fn template(&self) -> NodeTemplate {
        let mut skill =
            SkillFields::new(self.use_for, self.tools, self.max_iterations).with_role(self.role);
        if let Some(not_for) = self.not_for {
            skill = skill.with_not_for(not_for);
        }
        NodeTemplate::skill(
            self.id,
            self.title,
            skill,
            resolve_includes(self.body, RuleForm::Agent),
        )
    }

    /// The same guidance for an agent outside the app, which drives NodeSpace
    /// through the CLI: every rule include resolved to its shipped-skill
    /// form. The body's own prose names no tool, so it reads the same to both
    /// audiences.
    pub fn external_body(&self) -> String {
        resolve_includes(self.body, RuleForm::SkillMd)
    }
}

/// The built-in skills.
///
/// Each row produces one skill root node plus ordinary markdown children
/// (header/text, inferred from the guidance markdown's structure) carrying the
/// guidance body. Tool whitelists and max_iterations are still stored
/// as properties on the skill node — they're consumed by external (ACP) agents
/// that prefer the older skill-scoped flow. The local agent ignores them and
/// just uses the `use_for`/name returned by `search_skills`.
///
/// A row's `applies_to` names the schemas the skill is about; a row with none
/// is generic across every type and takes skill search's unlinked fallback.
/// Its `offered_for` names the links among them that carry the `offered`
/// mark.
pub const SKILL_SEEDS: &[SkillSeed] = &[
    SkillSeed {
        // Research & Search
        //
        // Names the retrieval verbs a user says, the way Node Creation
        // and Node Deletion name theirs. The prior wording ("Search and
        // explore the knowledge graph to find relevant information…")
        // lost "find nodes in nodespace" to Organization, Node Creation
        // and Node Deletion — each of which says "nodes" or "records"
        // — and was not retrieved at all.
        //
        // "Search stored knowledge" is here because the query the system
        // retrieves a lookup with carries it, after this description's
        // opening verbs (`routing::lookup_retrieval_query`):
        // a question has no retrieval verb of its own, and bare, it
        // embeds nearest whichever skill shares a noun with its topic.
        // Measured on the locked embedding model, this wording puts
        // every such query at rank 1 by 0.08 or more unless the topic
        // is another skill's own subject ("the merge gate" beside Node
        // Merge), where it places second. A draft without the phrase
        // scored the bare find verbs about 0.02 higher and those
        // queries 0.02–0.04 lower.
        //
        // Ends at the question forms on purpose. A closing "Explain,
        // describe, or summarize a topic." added nothing a routed
        // question needed and cost a write: measured with a workspace's own
        // guidance skills beside the built-in ones, it put this skill 0.002 above Relationship
        // Management on "point rebuild task at the decision it has to
        // respect", taking that skill's place in the top 3 and
        // `create_relationship` with it. Without the sentence the
        // margin is 0.006 the right way. A `not_for` naming the
        // linking verbs was measured too and rejected: it also dropped
        // this skill out of the top 3 on short lookups ("list specs on
        // sync"), which score low enough against any description to
        // sit closer to a `not_for`.
        //
        // Guarded in `tests/it/live_skill_retrieval_stability.rs` by
        // `lookups_route_research_and_search`,
        // `unrouted_find_requests_still_route_research_and_search`,
        // `lookups_naming_another_skills_subject_still_reach_research_and_search`,
        // and `research_and_search_does_not_displace_write_skills`.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c01",
        title: "Research & Search",
        use_for: "Find, look up, locate, list, or search for nodes, records, notes, and documents of any type that are already stored. Search stored knowledge to answer a question: how does something work, how is it applied, what is it, what does it do, why was it chosen.",
        tools: &["search_semantic", "search_nodes", "get_node", "run_query", "get_node_context", "get_related_nodes"],
        max_iterations: 4,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/research-and-search.md"),
    },
    SkillSeed {
        // Node Creation
        //
        // The body includes the shared named-record rule, so an agent
        // outside the app reads the same rule in its own vocabulary.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c02",
        title: "Node Creation",
        use_for: "Create new nodes, records, entries, or instances of any type — tasks, text notes, or custom types like Spec, ADR, Ticket. Use when user wants to add, create, or insert a new item, record, entry, or example of an existing type.",
        // `update_node` is whitelisted here as well as on Graph
        // Editing — deliberately, to remove a single point of failure
        // rather than because this skill is about editing.
        //
        // Every write tool in this seed set except `create_relationship`
        // was reachable from exactly ONE skill, while read tools sat in
        // six or seven. With RETRIEVAL_TOP_K = 3, that makes a write
        // tool's availability a lottery: if its sole owner misses the
        // window, the tool does not exist for that turn and the model
        // cannot call it however well it reasons.
        //
        // Measured on the locked model, 6 reps of the same seeded chain
        // on a warm index: the write turn failed 3 times, every failure
        // being a turn where Graph Editing placed 4th or worse and no
        // other candidate carried `update_node`. The two outcomes were
        // exactly:
        //   pass: Node Creation, Node Deletion, Graph Editing
        //   fail: Schema Creation, Node Deletion, Research & Search
        // Node Creation is present on the passing shape and is the
        // nearest neighbour of an update request in embedding space
        // ("add a record" and "change that record" are one user intent
        // expressed two ways), so it is the natural second home.
        //
        // Blast radius is UNCHANGED, not merely bounded: this skill
        // already whitelisted `create_node`, so `skill_is_mutating` was
        // already true for it and `score_bar_for` already returned
        // MUTATING. Adding another mutating tool moves nothing. The
        // destructive rung is untouched either way —
        // `stage2_permitted_names` admits destructive tools only from
        // the retrieval winner, and neither added tool is destructive.
        // `route_clarify` is here so this skill can hand an
        // already-exists collision back to the user rather than
        // resolving it by guessing. Without it, the guidance below
        // ("ask which they meant") would name a tool the turn cannot
        // reach, and the model's only options are to create a
        // duplicate or to refuse in prose — measured: a request to add a
        // named record to a list, with that record already in the graph
        // and rendered in MENTIONED ENTITIES, produced `create_node` and
        // a silent duplicate on 3 of 3 reps.
        //
        // `create_relationship` is here because `create_node` and `update_node`
        // refuse a relationship given as a field (a task's `assignee`) and tell
        // the caller to make the edge with it.
        tools: &["create_node", "update_node", "update_task_status", "create_relationship", "search_semantic", "search_nodes", "get_node", "route_clarify"],
        max_iterations: 3,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/node-creation.md"),
    },
    SkillSeed {
        // Schema Creation
        //
        // Argument shape (which fields to omit, enum value casing, the
        // `title_template` placeholder rule) lives on `create_schema`'s own
        // tool-schema descriptions (`local_agent/tools.rs`) — ADR-064 rule 1 — so
        // the rules that state only that shape (`no-name-title-field`,
        // `name-placeholder-exception`, `fields-from-request-only`, `enum-format`)
        // are not included in the body: duplicating a schema-stated rule into
        // prose is how the two drifted before (the `coreValues`/`core_values`
        // contradiction ADR-064 records). The worked JSON examples moved the same
        // way, onto `create_schema`'s own description, per ADR-038 Finding 2 (the
        // model reproduces the worked example's pattern, so the example belongs
        // where the model reads it right before calling).
        //
        // What the body holds is procedure: which tool to call, in what order, and
        // facts about the API's response contract (already-exists, validation-error
        // retry) that a schema cannot express. Those rules are included from
        // [`crate::skill_rules`], so they cannot drift from what an agent
        // outside the app reads: this skill fetched in its CLI form, and the
        // "Schema inspection and management" section of
        // `packages/skill/references/cli.md`, which renders the same rules.
        //
        // `SCHEMA_RULES_NOT_IN_PROMPT` (test-only, below this table) is the
        // explicit, reviewed record of every `SCHEMA_RULES` entry the body
        // deliberately does not include — see its own doc comment for why a
        // hand-maintained list, rather than nothing, is the guard.
        //
        // The description opens with the tracking verb itself. It said
        // "keep track of" and never "start tracking", and "start tracking
        // planning cycles" placed this skill fourth at 0.778, behind Graph
        // Editing, Relationship Management and Node Creation:
        // `create_schema` left the surface and the turn retried
        // `create_node` until it gave up. With the opening it leads at
        // 0.872, and leads the other tracking requests measured beside it
        // by 0.01 to 0.06.
        //
        // Two words and no more. "Start tracking or begin tracking a new
        // kind of thing: …" won the same requests by margins no larger
        // and also lifted this skill by about 0.03 on requests of every
        // kind, enough to lead a request to move one record's date over
        // Graph Editing (0.799 against 0.793). The verb moved inside
        // the existing sentence ("…a structured way to start tracking,
        // keep track of…") did not win the tracking requests at all.
        //
        // It has two measured costs, both on requests naming a spec, which
        // this description lists: "mark the offline sync spec as signed
        // off" led with Graph Editing by 0.017 and now leads with this
        // skill by 0.001, and "add the offline sync spec to the specs for
        // this cycle" led with Node Creation by 0.006 and now leads with
        // this skill by 0.005. The tool each needs is still offered, but
        // without its declared fields: those come only from the candidates
        // at the turn's top score (`routing::declare_write_tool_fields`),
        // and that is now this skill. What Stage 2 does with either
        // request was not measured.
        //
        // A third cost is not of the opening but of the embedding: a new
        // kind of record whose nouns are another skill's subject leads
        // with that skill. "keep track of incident postmortems with
        // severity and review date" leads with Graph Editing, 0.889 to
        // 0.868. Naming the details a new kind carries here ("…such as a
        // priority, an owner, or a date") lifted this skill on requests of
        // every kind, as the longer opening did, and was not kept. No
        // wording here pays that cost: routing reads the request's shape
        // off the query and searches for this skill by its capability
        // (`routing::is_new_kind_shaped`, `routing::retrieve_candidates`).
        // What was measured is on
        // `a_new_kind_of_record_with_named_details_leads_with_schema_creation`.
        // Guarded in `tests/it/live_skill_retrieval_stability.rs` by
        // `start_tracking_requests_route_schema_creation`,
        // `tracking_one_existing_record_still_reaches_a_record_skill`,
        // `updates_to_one_record_do_not_lead_with_schema_creation`,
        // `adds_to_an_existing_list_keep_a_skill_that_can_create` and
        // `a_new_kind_of_record_with_named_details_leads_with_schema_creation`.
        //
        // The `not_for` names the two requests that share this skill's
        // nouns and define nothing: one more record of a kind that is
        // already there, and a saved view. Without it "add a new
        // customer called Harbor Freight" led with this skill (0.745
        // over Node Creation's 0.737); with it Node Creation leads and
        // this skill scores 0.718. Its measured cost is "create a record
        // of who made which architecture decision", a tracking request
        // worded as one record, which this skill led at 0.897 and now
        // ranks third on at 0.844.
        //
        // The quoted phrases that end the `use_for` ("…or says 'new
        // type', 'node type', …, 'rename a field'") read as a list of
        // trigger words, and they are measured. Without them "add a
        // priority field to the ticket type" no longer leads with this
        // skill, "add a priority field to my invoices" leaves it out of
        // the candidates (Graph Editing 0.820, Organization 0.798, Node
        // Creation 0.786), and "set up a board of tickets by status", a
        // saved view, leads with it. They stay.
        //
        // Wording is measured here as it was for Graph Editing. "Add
        // another one of a kind that is already tracked." fixed the same
        // request and dropped this skill out of the window on four of
        // its own ("track architecture decisions and who made them"
        // among them); naming "customer, ticket or invoice" dropped it
        // on "add a priority field to my invoices". Guarded by
        // `one_more_record_or_a_saved_view_does_not_lead_with_schema_creation`
        // and `schema_creation_not_for_leaves_tracking_scores_unchanged`.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c03",
        title: "Schema Creation",
        use_for: "Start tracking: set up a structured way to keep track of, log, or maintain records for a kind of thing the user hasn't stored before — specs, sprints, releases, tickets, or any recurring category of item with its own details to fill in. Also covers defining a new entity type or schema with custom fields, enums, and relationships, or modifying an existing schema. Use when the user wants a place to record or organize instances of something new, or says 'new type', 'node type', 'define fields', 'create schema', 'update schema', 'add a field', 'rename a field', or wants to design or change a kind of entity like Spec, Ticket, or ADR.",
        tools: &["create_schema", "update_schema", "get_node"],
        max_iterations: 3,
        not_for: Some("Add one record of a kind that already exists. Save a view, a filter or a query."),
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/schema-creation.md"),
    },
    SkillSeed {
        // Graph Editing
        //
        // The body includes shared interaction rules from
        // [`crate::skill_rules`] (find-then-act, ambiguity clarification,
        // dedicated task-status verb, success-means-stop).
        //
        // The allowed-values / id-provenance rules are stated in prose there
        // as well as on `update_node`'s own schema (`local_agent/tools.rs`) — not a
        // duplication ADR-064 forbids, because this text is procedure (WHEN to
        // treat a description as already-resolved vs. needing `resolve_query`),
        // not argument shape. The two invoice worked examples formerly here are
        // deleted outright rather than reworded: no case exercising this skill
        // needs a worked clarification example, and a business-domain one taught
        // nothing this text's own principle didn't already state.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c04",
        title: "Graph Editing",
        // Names the completion states users actually say ("mark it
        // resolved", "mark it paid"). The prior wording ("Modify
        // existing nodes... update content, properties, titles, and
        // metadata") missed the top-3 for 5 of 7 such requests on the
        // locked embedding model, while the conflict skill (then
        // titled "Conflict Resolution") won them on the shared word
        // "resolve" and left no write tool on Stage 2's surface. Now
        // in the top-3 for all 7.
        //
        // Kept narrow on purpose. A broader draft listing "closed" and
        // "paid" as nouns ("the invoice is paid, the ticket is closed")
        // outranked Node Deletion on "remove the closed tickets",
        // silently withholding delete_node; "keep it" / "stay" is what
        // holds deletion requests on Node Deletion. Guarded in
        // `tests/it/live_skill_retrieval_stability.rs` by
        // `completion_state_updates_route_graph_editing`,
        // `control_conflict_requests_still_route_conflict_journal`,
        // and `control_deletion_requests_are_not_outranked_by_graph_editing`.
        use_for: "Update a record that already exists and keep it: mark it resolved, done, or paid, or set or change one of its fields, status, title, or content. Use when the user wants an existing item to stay but move to a new state. For tasks, use update_task_status to change status.",
        // `create_node` is whitelisted here as the mirror of
        // `update_node` on Node Creation: "record this" and "change
        // that" are the same user intent inflected two ways, and either
        // skill can win retrieval on either phrasing. Pairing them means
        // whichever one places, the turn can still write. See
        // `no_write_tool_is_reachable_from_only_one_skill`.
        //
        // `create_relationship` is here for the same reason as on the skill it
        // is paired with: the refusal of a relationship given as a field names it.
        tools: &["update_node", "update_task_status", "create_node", "create_relationship", "get_node", "search_nodes", "search_semantic", "resolve_query", "route_clarify"],
        max_iterations: 3,
        // "remove the resolved tickets" still out-ranked Node Deletion
        // (0.855 vs 0.841) on "mark it resolved": the two requests
        // differ only in the verb, which the embedding barely weights.
        // No description wording separates them — every variant that
        // lowered this skill on the deletion request lowered it by
        // the same amount on "mark incident resolved", leaving that
        // completion-state guard 0.003 from falling out of the top 3.
        //
        // A `not_for` is scored against the query separately and
        // costs this skill only on requests closer to it than to the
        // `use_for` (`skill_ops::not_for_penalized_score`). This
        // one puts Node Deletion first on "remove the resolved
        // tickets" by +0.047 and leaves every completion-state score
        // unchanged. Its one measured cost: "remove the due date from
        // the launch task" (a field, not a record) loses 0.009 and
        // stays in the top 3.
        //
        // Wording is measured, not intuitive. Two longer drafts ("…or
        // get rid of records so they no longer exist", "Delete or
        // remove records.") also lowered "mark the outage report done"
        // or "record that we decided to use Postgres" by 0.02–0.035;
        // bare verbs aimed at "them" lowered nothing but deletions.
        // Guarded in `tests/it/live_skill_retrieval_stability.rs` by
        // `remove_requests_mentioning_a_state_route_node_deletion`,
        // `removing_a_field_still_reaches_graph_editing`, and
        // `graph_editing_not_for_leaves_completion_state_scores_unchanged`.
        not_for: Some("Remove them, delete them, get rid of them, purge them."),
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/graph-editing.md"),
    },
    SkillSeed {
        // Relationship Management
        //
        // The body of the Relationship Management skill, including the
        // shared direction, reverse-traversal and success-means-stop rules.
        // The direction rule is included here as well as stated on
        // `create_relationship`'s own `from_id`/`to_id` parameter descriptions
        // (`local_agent/tools.rs`) — a deliberate duplication, not a drift risk left
        // unguarded: `create_relationship` is whitelisted by BOTH this skill and
        // Organization (this table's "Organization" row), and Organization's
        // own guidance does not restate it. A turn routed to Organization instead of
        // here would see `create_relationship` with only the tool schema's copy of
        // the rule, so the tool schema alone must already carry it — the same
        // reachability argument the Graph Editing row's comment makes for its
        // id-provenance rules.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c05",
        title: "Relationship Management",
        // The prior wording ("Create connections between nodes,
        // explore relationships, and traverse the knowledge graph")
        // never used the verbs a user actually says for linking two
        // things, so it lost Stage-2 retrieval outright on "point
        // rebuild task at the decision it has to respect" — this
        // skill's own score did not even reach the printed top-3
        // against that query.
        //
        // Measured on the locked embedding model against that exact
        // query plus the seeded control prompts for Node Creation,
        // Graph Editing, Node Deletion, Schema Creation, and
        // Organization: an earlier draft leaning on generic
        // "link"/"connect"/"associate"/"relates to" vocabulary DID
        // clear RETRIEVAL_TOP_K on the failing query, but that same
        // generic vocabulary crowded Organization itself out of its
        // own top-3 on "Add this note to my reading list collection"
        // — reproducing this exact defect for a different skill,
        // since Organization also whitelists create_relationship and
        // its own description already uses "categorize"/"group",
        // semantically adjacent to "associate"/"relate". Dropping the
        // generic verbs and leading with "edge" plus the query's own
        // "depends on"/"must respect"/"points at" phrasing clears the
        // failing query (Relationship Management: unranked 6th at
        // ~0.803 -> 2nd at ~0.837) without displacing Organization's
        // own top-3 on its control prompt.
        //
        // That wording still never led a linking request said in a
        // user's words: across the confusion matrix it was first on
        // none of seven and unranked on three ("attach the contract to
        // the Harbor Freight account": 9th at 0.604 behind Graph
        // Editing's 0.672). Leading with the verbs themselves, aimed at
        // "one record to another" where the earlier draft's were bare,
        // puts it first on that request (0.719), on "connect the retro
        // notes to the sprint they belong to" (9th at 0.720 -> first at
        // 0.805) and on "link this invoice to the Acme account" (0.710
        // -> 0.793), and Organization keeps its control prompt.
        // Appending the same verbs to the "edge" sentence instead moved
        // the first of those by 0.026 and changed no rank.
        //
        // "record an edge between two nodes" stays, beside the verbs. A
        // request Stage 1 words that way ("record an edge between the
        // rebuild task and the storage decision") leads with this skill
        // by 0.001 with it, and with Graph Editing (0.895) without it,
        // this skill outside the top three; the phrase moved to the end
        // of the text did not restore it.
        //
        // The phrase has costs of its own against the wording without
        // it: the lead on "connect the retro notes…" over Node Merge
        // narrows from 0.025 to 0.004, on "attach the contract…" from
        // 0.087 to 0.047, and "which tasks depend on the API
        // migration?" falls from first (0.805) to third (0.783).
        //
        // Both sentences of the `not_for` are measured. Without the
        // first, "start keeping tabs on who owes me money" pushes
        // Schema Creation out of the window (this skill 0.827, Schema
        // Creation 0.805). Without the second, this skill led "mark the
        // outage report done" over Graph Editing by 0.002; with it
        // Graph Editing leads by 0.032. The second sentence lowers
        // three linking requests: "link this invoice to the Acme
        // account" by 0.006 (still first), "point rebuild task at the
        // decision it has to respect" by 0.024 (second to third, still
        // in the window) and "this task depends on the API migration"
        // by 0.020, which this skill does not win either way. Guarded in
        // `tests/it/live_skill_retrieval_stability.rs` by
        // `linking_requests_route_relationship_management`,
        // `add_shaped_requests_for_another_skill_keep_their_leader` and
        // `relationship_management_not_for_leaves_linking_scores_unchanged`.
        //
        // The last sentence of the `use_for` ("Ask which tasks or other
        // records depend on, are blocked by or are linked to a given
        // one.") is measured too; the scores below are those of the
        // earlier sentence, "Show which records depend on or are linked
        // to one.", and are kept as the evidence for having a sentence. Without it this
        // skill loses the lead on "record an edge between the rebuild
        // task and the storage decision" to Graph Editing (0.890 against
        // 0.895) and on "connect the retro notes to the sprint they
        // belong to" to Node Merge (0.799 against 0.801), and leaves the
        // candidates of "which tasks depend on the API migration?".
        use_for: "Link, connect or attach one record to another, or record an edge between two nodes: say that a task or note depends on, is blocked by, belongs to, must respect, or points at another record. Ask which tasks or other records depend on, are blocked by or are linked to a given one.",
        tools: &["create_relationship", "delete_relationship", "update_relationship", "get_related_nodes", "get_node", "search_semantic", "search_nodes"],
        max_iterations: 3,
        not_for: Some("Start keeping track of a kind of thing. Mark it done, resolved or paid."),
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/relationship-management.md"),
    },
    SkillSeed {
        // Node Deletion
        //
        // The body of the Node Deletion skill, including the
        // shared find-then-act, single-item-per-call, and success-means-stop rules.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c06",
        title: "Node Deletion",
        // Destructive verbs ONLY. Two rules, both learned from
        // measurement, and both about what an embedding encodes.
        //
        // 1. No generic noun tail. An earlier wording ended "...remove,
        //    delete, or trash a node or record", and that trailing noun
        //    made this skill an attractor for anything node-shaped: it
        //    was retrieved on turns that recorded a decision, marked a
        //    status, set a due date, and asked a plain question. Every
        //    one of those prompts is *about* a node or record; only the
        //    verb distinguishes them.
        //
        // 2. NO DISCLAIMER NAMING OTHER OPERATIONS. The fix for (1)
        //    appended "— not to record, update, mark, or look something
        //    up", which made things worse in a way prose review cannot
        //    catch: embeddings have no notion of negation. A sentence
        //    listing "record, update, mark, look up" embeds NEARER those
        //    intents, not further from them. The disclaimer meant to
        //    exclude update requests is what pulled this skill onto them.
        //
        //    Measured on the locked model, write turn "The five-day one
        //    got signed off — mark it that way": this skill was in the
        //    Stage-2 top-3 on ALL 18 turns of a 6-rep run, including all
        //    three that then failed for want of `update_node`. The word
        //    "mark" in the disclaimer is in the user's prompt.
        //
        // The rule this encodes: a retrieval description may contain only
        // words for what the skill DOES. Scoping ("use this only when…")
        // belongs in the instruction subtree, which the model reads as
        // text — not in the description, which is what gets embedded.
        use_for: "Delete, remove, erase, purge, discard, trash, drop, or get rid of stored content. Take something out of the knowledge graph permanently.",
        // `delete_comment` is here, not on Commenting on a Node: it removes
        // what a person wrote, so the skill that offers it takes the
        // destructive score bar, and a request to delete is routed here by
        // its verb. Commenting on a Node keeps the ordinary bar for reading
        // and writing comments.
        tools: &["delete_node", "delete_comment", "get_node", "search_semantic", "search_nodes"],
        max_iterations: 3,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/node-deletion.md"),
    },
    SkillSeed {
        // Commenting on a Node
        //
        // The one skill that teaches reading and writing a node's comments,
        // to the local agent through its comment tools and to an agent
        // outside the app through `nodespace comment` and `node get
        // --comments`, from the same body. Deleting a comment is Node
        // Deletion's, which holds the destructive tool.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c24",
        title: "Commenting on a Node",
        //
        // Measured on the locked embedding model with the confusion matrix.
        // The `use_for` names the act ("comment on", "post a comment") and
        // not the verb "add": a wording that opened "Add a comment to a
        // node" won every comment request but led "Add a new task to follow
        // up with the vendor" and "add a task to call the roofer", taking
        // `create_node`'s declared fields off those turns. Without the
        // "post" clause "add a comment to the caching spec" scored 0.760;
        // with it 0.775, Node Creation 0.780, so that request keeps this
        // skill in the window without leading. The `not_for` takes "delete
        // the comment I left on the venue list" from this skill (which led it
        // at 0.865) to Node Deletion, which holds `delete_comment`. Its second
        // sentence keeps "Add this note to my reading list collection" with
        // Organization: without it this skill ranked second there on every
        // rep and pushed Organization out of the top 3
        // (`control_prompt_still_routes_organization_every_rep`). Its third
        // keeps a question waiting on the user away from this skill: Stage 1
        // writes "deal with pending question for me to reply to" for one, and
        // with this skill leading on "reply" (0.849, now 0.791) the agent
        // recorded an answer instead of asking the user. The guards and the
        // cost to comment requests are in
        // `commenting_not_for_leaves_comment_scores_unchanged`.
        use_for: "Comment on a node: post a comment on it or on words in its text, reply to a comment, edit a comment, read its comments and replies and what people said.",
        tools: &["get_node", "get_node_context", "add_comment", "reply_to_comment", "edit_comment", "search_semantic", "search_nodes"],
        max_iterations: 5,
        not_for: Some("Delete a comment. Add a note to a collection, a folder or a list. A pending question waiting on the user to answer."),
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/commenting-on-a-node.md"),
    },
    SkillSeed {
        // Conflict Journal
        //
        // Covers the read tools (`list_conflicts`, `get_conflict`) and the two
        // non-destructive resolution actions (`dismiss_conflict`,
        // `adopt_existing_conflict`). `merge_conflict` is deliberately NOT
        // whitelisted here — it archives a node and re-points its edges, the same
        // "cannot be undone" shape as `delete_node`, so it stays single-owner (see
        // `SINGLE_OWNER_BY_DESIGN` in this module's tests) rather than being offered
        // alongside the lower-stakes actions in this skill.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c07",
        title: "Conflict Journal",
        // No form of "resolve" in the title or description. Those two
        // are what gets embedded (the guidance markdown is not), and
        // the shared word made this skill the rank-1
        // attractor for any request mentioning "resolved": "delete
        // the resolved incidents" ranked it above Node Deletion
        // (0.978 vs 0.904) on the locked embedding model, and since
        // `delete_node` is offered only from the top tool-bearing
        // candidate, the deletion was silently withheld. Rewording
        // the description alone never fixed it — the title "Conflict
        // Resolution" carried the pull by itself. Guarded in
        // `tests/it/live_skill_retrieval_stability.rs` by
        // `deletion_requests_mentioning_resolved_route_node_deletion`
        // and `control_conflict_requests_still_route_conflict_journal`.
        use_for: "List, inspect, or dismiss conflicts between colliding nodes recorded in the conflict journal: two records that claim the same identity, duplicates, or sync collisions.",
        tools: &["list_conflicts", "get_conflict", "dismiss_conflict", "adopt_existing_conflict", "search_nodes"],
        max_iterations: 3,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/conflict-journal.md"),
    },
    SkillSeed {
        // Node Merge
        //
        // The body of the Node Merge skill, including the shared
        // success-means-stop rule.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c08",
        title: "Node Merge",
        // `merge_conflict` is destructive (archives the loser node,
        // re-points its edges) the same way delete_node is, so this
        // skill is single-owner by the same ADR-038 reasoning
        // (`SINGLE_OWNER_BY_DESIGN` in this module's tests) rather
        // than being folded into Conflict Journal's lower-stakes
        // whitelist.
        use_for: "Merge two nodes that both represent the same real thing into one, combining their data and archiving the loser. Use when the user wants two duplicate or colliding records combined into a single record.",
        tools: &["merge_conflict", "dismiss_conflict", "adopt_existing_conflict", "get_conflict", "get_node", "search_nodes"],
        max_iterations: 3,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/node-merge.md"),
    },
    SkillSeed {
        // Play Workflow State
        //
        // Covers only `get_workflow_state` — the one Play/Playbook operation that
        // needs its own tool (list/logs/enable/disable all reduce to `search_nodes`/
        // `update_node`, which the model already reaches through other skills, per
        // ADR-035's capability-parity clause).
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c09",
        title: "Play Workflow State",
        use_for: "Check why a Play automation rule hasn't fired for a node, or what conditions are still unmet, by evaluating that node against every active Play rule that could apply to it. Use when the user asks why an automation, rule, or workflow hasn't triggered, or wants to know what's missing before it will.",
        tools: &["get_workflow_state", "search_semantic", "search_nodes"],
        max_iterations: 3,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/play-workflow-state.md"),
    },
    SkillSeed {
        // Play Authoring (ADR-090 §6)
        //
        // The one built-in linked to a schema: `applies_to → play`. A turn
        // that routes to it alone is held to plays, and `get_play` hands it
        // the schemas of the types the rules walk, since a held turn cannot
        // search for them.
        //
        // The rule shape is stated on `update_play`'s parameter schema
        // (ADR-064 rule 1). The body holds procedure: read first, ask before
        // a rules write, write the list whole, repair from the errors. Its two
        // description rules are the fragments the shipped command reference
        // renders (`PLAY_RULES`), so both audiences read one text.
        //
        // The description names changing a play and switching it, and says
        // nothing of why a rule has not fired: that is Play Workflow State's
        // request, and the two share every noun.
        id: PLAY_AUTHORING_SKILL_ID,
        title: "Play Authoring",
        use_for: "Change a Play automation: edit when a rule runs, its conditions, or its actions, add or remove a rule, or turn the Play on or off. Use when the user wants an automation, rule, or workflow to behave differently or to stop running.",
        // The `not_for` is what separates the two. Without it "why didn't the
        // play trigger for that story?" led with this skill, 0.887 to Play
        // Workflow State's 0.863, putting a write skill first on a question
        // that asks for no change. With it Play Workflow State leads every
        // such question (that one 0.863 to 0.846), and each request to change
        // or switch a play scores exactly what it did without one.
        //
        // Worded as the diagnosis, not the verb. A first draft, "Why a rule
        // has not fired, or what is still missing before it runs.", also
        // lowered "make that rule fire only for high priority tasks" from
        // 0.883 to 0.838, 0.006 above Play Workflow State: "fire" and "runs"
        // are how a user asks to change a rule too. Guarded in
        // `tests/it/live_skill_retrieval_stability.rs` by
        // `play_change_requests_route_play_authoring` and
        // `control_why_a_rule_has_not_fired_still_routes_play_workflow_state`.
        //
        // `route_clarify` is how the skill asks before a rules write.
        // `search_nodes` finds a play by name; on a held turn its
        // `node_type` is limited to `play`.
        tools: &["get_play", "update_play", "search_nodes", "route_clarify"],
        // Read, write, and two repairs of a rejected write.
        max_iterations: 5,
        not_for: Some("Diagnose why nothing happened for a node: which conditions are still unmet."),
        applies_to: &[nodespace_core::models::PLAY_NODE_TYPE],
        offered_for: &[nodespace_core::models::PLAY_NODE_TYPE],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/play-authoring.md"),
    },
    SkillSeed {
        // Building and Changing a View (ADR-100 §6)
        //
        // The skill a chat bound to a saved query pins. It explains a view,
        // answers what it can be filtered and sorted on from the graph, and
        // changes it after saying what will change. The description names
        // changing a view, so a request to find nodes still goes to search.
        id: QUERY_BUILDING_SKILL_ID,
        title: "Building and Changing a View",
        use_for: "Explain a saved view or saved query: what it lists, what its filters and sorting are, and why a node is in it. Change the saved view's filters, sorting, row limit or board layout.",
        tools: &["get_node", "search_nodes", "update_node", "run_query", "route_clarify"],
        // Read the view, read the type, and a write with two repairs.
        max_iterations: 5,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        // The procedure lane: a chat bound to a query pins it, so retrieval
        // is not how it is reached, and in the tool lane its place in the
        // window cost other skills theirs on requests that name no view.
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/building-a-view.md"),
    },
    SkillSeed {
        // Understanding and Changing a Type (ADR-100 §5)
        //
        // The skill a chat bound to a schema pins. It says which case the type
        // is in (built in, with `fields` and `custom_fields`, or the user's own,
        // with every field its own) before it offers a change, guides a well-formed field, and looks up what names
        // a field before a rename or a removal. Schema Creation makes a new
        // type; this one explains and changes one that exists, and is reached
        // only by being pinned, so its description names no request that a
        // request to define a type would match.
        id: SCHEMA_CHANGING_SKILL_ID,
        title: "Understanding and Changing a Type",
        use_for: "Explain a type: what its fields mean, which values a field takes, what the type extends and what may be changed on it. Change a type: add a field, change a field, add a value to a list, or remove a field, after checking which saved queries, plays and title templates name it.",
        tools: &["get_node", "update_schema", "update_node", "search_nodes", "route_clarify"],
        // Read the type, a write, and two repairs of a rejected write.
        max_iterations: 5,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        // The procedure lane: a chat bound to a type pins it, so retrieval is
        // not how it is reached.
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/understanding-a-type.md"),
    },
    SkillSeed {
        // Bulk Import
        //
        // The body of the Bulk Import skill, including the shared
        // no-followup-search success rule.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0a",
        title: "Bulk Import",
        use_for: "Import documents and create node hierarchies from markdown. Use when user wants to import, bulk create, or create nodes from a markdown document, or to put a document, a page or a Google Doc into NodeSpace, copy it here, or save it as nodes.",
        tools: &["create_nodes_from_markdown"],
        max_iterations: 2,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/bulk-import.md"),
    },
    SkillSeed {
        // Organization
        //
        // The body of the Organization skill, including the shared
        // find-then-act, collection-at-create-time, and success-means-stop rules.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0b",
        title: "Organization",
        // The earlier wording named only "add to a collection,
        // categorize, or group", and lost the other ways the request
        // is said: "file these under the Q3 folder" ranked it 10th
        // (0.737, Bulk Import leading at 0.833) and "move the recipe
        // notes into the Cooking collection" 3rd (0.790, behind Node
        // Creation's 0.821). Naming folders, filing and moving puts it
        // first on both (0.834 and 0.840).
        //
        // Both sentences of the `not_for` are measured. Without the
        // first, the new wording took "start keeping tabs on who owes
        // me money" from Schema Creation; without the second it led
        // two raw questions ("explain how the frontend persistence
        // layer works": 0.774 over Research & Search's 0.761). A
        // version nearer the old sentence shape ("…file under a
        // folder, move into a collection, categorize, or group nodes")
        // dropped the skill out of the window on "Add this note to my
        // reading list collection". The `not_for` costs it 0.048 on
        // "categorize these receipts as business expenses" (0.821 to
        // 0.772, still first) and 0.024 on that reading-list request
        // (0.833 to 0.809, still in the window). Guarded in
        // `tests/it/live_skill_retrieval_stability.rs` by
        // `filing_requests_route_organization`,
        // `control_prompt_still_routes_organization_every_rep` and
        // `organization_not_for_leaves_filing_scores_unchanged`.
        use_for: "Organize nodes into collections, folders and categories: file them under one, move them into it, add them to a collection, categorize, or group them.",
        // `update_node` and `create_node` are here because the shared rules
        // tell the model to call them: add an existing node to a collection
        // with `update_node` and the collection path, and pass the collection
        // to `create_node` when creating. The turn refuses a call to a tool it
        // did not offer, so a whitelist without them left both instructions
        // unreachable when this skill led retrieval.
        //
        // Blast radius is unchanged: `create_relationship` already makes this
        // skill mutating, so `score_bar_for` returns the same bar, and neither
        // added tool is destructive.
        tools: &["create_relationship", "delete_relationship", "get_node", "search_semantic", "search_nodes", "update_node", "create_node"],
        max_iterations: 3,
        not_for: Some("Start keeping track of a kind of thing. Explain how something works."),
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Tool,
        body: include_str!("seeds/skills/organization.md"),
    },
    // The procedures of the spec, issue and decision model (ADR-092 §8).
    //
    // Each links to the types its steps read and write, so a turn routed to
    // it alone is held to them. That includes the content types a step
    // writes beneath a record: a criterion or checklist item is a `checkbox`,
    // and evidence, a review note and a decision's body are `text`.
    //
    // The bodies name no tool: every step that has to say how it is done is
    // a rule with a form for each reader, and the steps over saved queries
    // and context reads are rules for the same reason.
    //
    // Where each `use_for` ranks, and which neighbour it sits closest to, is
    // recorded in `tests/golden/skill_retrieval/current.tsv`.
    SkillSeed {
        // Writing a Spec
        //
        // Adapted from `to-spec` (mattpocock/skills, MIT). Attached to
        // "Specs by status", so a spec carries it. It names Asking the User.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0d",
        title: "Writing a Spec",
        use_for: "Write a spec: capture a feature's objective, boundaries, where its tests go and its success criteria as a draft spec for the user to approve. Use when the user wants to spec out a feature, write its requirements or acceptance criteria, or approve, revise or supersede a spec.",
        // `route_clarify` is how the skill asks before an approval, and
        // `create_relationship` links the decisions the spec records.
        tools: &["create_node", "update_node", "create_relationship", "search_nodes", "get_node", "route_clarify"],
        // A find, the spec, a header and its items for each section, a
        // criterion each, and the question. A call is an iteration.
        max_iterations: 40,
        not_for: Some("Plan out how to build something."),
        applies_to: &[
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Decision.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Header.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Spec.as_str()],
        attached_to: &[SPECS_BY_STATUS_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/writing-a-spec.md"),
    },
    SkillSeed {
        // Splitting a Spec into Issues
        //
        // Adapted from `to-tickets` and the agent brief of `triage`
        // (mattpocock/skills, MIT). Only a spec is split: a change that needs
        // no spec is one issue, written by Creating an Issue. Attached to
        // "Specs by status".
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0f",
        title: "Splitting a Spec into Issues",
        use_for: "Split an approved spec into issues, each with an acceptance checklist, a brief and blocking links. Use when the user wants a spec broken down into issues.",
        tools: &["create_node", "create_relationship", "get_related_nodes", "get_node_context", "get_node", "search_nodes", "route_clarify"],
        // An issue, its brief's sections, its checklist and its links, for
        // several. A call is an iteration.
        max_iterations: 80,
        not_for: None,
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Project.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Header.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Spec.as_str()],
        attached_to: &[SPECS_BY_STATUS_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/splitting-into-issues.md"),
    },
    SkillSeed {
        // Asking the User
        //
        // Adapted from `grilling` (mattpocock/skills, MIT) with the decision
        // brief of gstack (MIT). Attached to the board the planning
        // procedures are attached to, so a spec carries it, and
        // named by those procedures. Its description finds it with no task.
        id: ASKING_THE_USER_SKILL_ID,
        title: "Asking the User",
        use_for: "Work through something unclear with the user, one question at a time, until nothing is assumed. Use when the user says this is unclear or they are not sure what they want, when a request is ambiguous, or when they want to think something through.",
        tools: &["route_clarify", "search_nodes", "get_node", "get_node_context"],
        // A lookup, and a question per round.
        max_iterations: 6,
        // Separates it from Explaining on the request that is not a decision.
        not_for: Some("The user does not understand something or asks what it means."),
        applies_to: &[],
        offered_for: &[],
        attached_to: &[SPECS_BY_STATUS_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/asking-the-user.md"),
    },
    SkillSeed {
        // Explaining
        //
        // Adapted from `wait-what` and `teach` (mattpocock/skills, MIT).
        // Writes nothing. Named by Asking the User.
        id: EXPLAINING_SKILL_ID,
        title: "Explaining",
        use_for: "Explain something in plain words: re-pitch the one part the user did not follow, with a little context and an example. Use when the user says they do not understand or do not follow, or asks what something means.",
        tools: &["get_node", "search_nodes", "search_semantic"],
        max_iterations: 4,
        not_for: None,
        applies_to: &[],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/explaining.md"),
    },
    SkillSeed {
        // Implementing an Issue
        //
        // One procedure start to finish, attached to nothing: it has no node
        // of its own to attach to, and is found by what it is for (ADR-094,
        // amendment of 2026-11-03). Its first step carries the search for the
        // ready issues. Adapted from `implement`, `implement-spec` and `tdd`
        // (mattpocock/skills, MIT).
        id: IMPLEMENTING_AN_ISSUE_SKILL_ID,
        title: "Implementing an Issue",
        use_for: "Implement an issue from the ready queue: take the next ready issue, start it, work through its checklist with evidence, record the pull request, and see it through review. Use when the user says to pick up the next issue or task, do the ready work, or continue or resume the issue or task in progress.",
        tools: &["search_nodes", "get_node_context", "update_task_status", "update_node", "create_node", "get_node", "create_relationship", "delete_relationship", "route_clarify"],
        // A list, a read, a start, and per item a tick and its evidence.
        max_iterations: 40,
        not_for: None,
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Issue.as_str()],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/implementing-an-issue.md"),
    },
    SkillSeed {
        // Reviewing an Issue
        //
        // The procedure of the "Awaiting review" queue, for whoever works
        // it, and never the session that implemented the issue. Adapted from
        // `code-review` (mattpocock/skills, MIT), the review triage of
        // OneRedOak/claude-code-workflows (MIT) and the plan-completion
        // audit of garrytan/gstack (MIT).
        id: REVIEWING_AN_ISSUE_SKILL_ID,
        title: "Reviewing an Issue",
        use_for: "Review an issue that is awaiting review: check the pull request and the evidence against the issue's checklist and the project's standards, record each finding and the review's outcome, and approve it or send it back. Use when the user asks for a review of finished work, or to work the review queue.",
        tools: &["run_query", "get_node_context", "get_node", "update_task_status", "update_node", "create_node", "route_clarify"],
        // The reads, a note, a section and its items, and per finding a
        // write and a decision.
        max_iterations: 40,
        // Separates it from Recording a Decision in the procedure lane on a
        // request to point an issue at a decision; the matrix holds it.
        not_for: Some("Link or point one record at another."),
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Header.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Issue.as_str()],
        attached_to: &[AWAITING_REVIEW_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/reviewing-an-issue.md"),
    },
    SkillSeed {
        // Addressing Review Findings
        //
        // The procedure of the "Changes requested" queue, for the session
        // that implemented the issue. Adapted from the address step of
        // `review-triage` (OneRedOak/claude-code-workflows, MIT).
        id: ADDRESSING_REVIEW_FINDINGS_SKILL_ID,
        title: "Addressing Review Findings",
        use_for: "Fix what a code review found: work through each finding it left on the pull request, check each fix with evidence, and send the change back to be reviewed again. Use when the user says the review came back with changes requested, or to work the changes requested queue.",
        tools: &["run_query", "get_node_context", "get_node", "update_node", "create_node", "update_task_status", "route_clarify"],
        // The reads, and per finding a test, its tick and its evidence.
        max_iterations: 40,
        not_for: Some("Find out why something happened, or write up what was found as a new issue or bug."),
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Issue.as_str()],
        attached_to: &[CHANGES_REQUESTED_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/addressing-review-findings.md"),
    },
    SkillSeed {
        // Creating an Issue
        //
        // Adapted from the triage procedure of `mattpocock/skills` (MIT
        // licensed). Found by the skill match whenever a change that did not
        // come from a spec is about to be recorded. Shaping happens here, at
        // creation: nothing is triaged later.
        id: CREATING_AN_ISSUE_SKILL_ID,
        title: "Creating an Issue",
        use_for: "Record newly found work that has no spec as an issue: a bug report, a chore, or a follow-up found in the middle of other work. Check it is not already built or declined, reproduce the bug, and write its brief and checklist so it is ready the moment it exists.",
        tools: &["search_nodes", "get_node", "get_related_nodes", "create_node", "update_node", "create_relationship", "update_task_status", "create_question_task", "create_task", "route_clarify"],
        // Two finds, the issue, its brief and checklist, the project link, and
        // the question that settles its size.
        max_iterations: 14,
        not_for: None,
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Text.as_str(),
            CoreNodeType::Decision.as_str(),
        ],
        offered_for: &[CoreNodeType::Issue.as_str()],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/creating-an-issue.md"),
    },
    SkillSeed {
        // Answering a Question
        //
        // The procedure for a question that work waits on (ADR-099): put
        // down for the person who owes it, as a task that blocks the work,
        // and answered by them. Its first step carries the search for what
        // is waiting. It records the user's answer and never gives one.
        id: ANSWERING_A_QUESTION_SKILL_ID,
        title: "Answering a Question",
        use_for: "Put a question that work waits on to the person who owes the answer, show what is waiting on the user, and record their answer to each question, so the blocked work can go on. Use when someone has to confirm or decide something before work can go on.",
        tools: &["search_nodes", "get_node_context", "get_node", "get_related_nodes", "create_node", "create_relationship", "update_task_status", "create_question_task", "route_clarify"],
        max_iterations: 6,
        not_for: None,
        applies_to: &[CoreNodeType::Task.as_str(), CoreNodeType::Person.as_str(), CoreNodeType::Text.as_str()],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/answering-a-question.md"),
    },
    SkillSeed {
        // Completing an Issue
        //
        // What the rules on `done` ask for, and what each rejection means,
        // and the commit that landed recorded before it. It ticks nothing:
        // an item is ticked by whoever met it.
        //
        // Its `not_for` opens with the plain to-do. "close out the task to
        // buy milk" ranks this skill above every tool skill on retrieval
        // alone (0.859), so the procedure lane offers it; the penalty applies
        // only when a request is nearer the `not_for` than the `use_for`, and
        // the same sentence placed last, or reworded as an errand or a
        // reminder, left the score where it was.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c12",
        title: "Completing an Issue",
        use_for: "Close out an issue whose pull request has merged: record the commit that landed and mark it done, and resolve an issue that cannot be marked done because a blocker or an open item stops it. Use when the user wants an issue closed out, or it won't let them mark an issue done.",
        tools: &["get_node_context", "update_task_status", "update_node", "get_node", "search_nodes"],
        // A read, the commit, the status, and a repair.
        max_iterations: 5,
        not_for: Some("Close out or tick off a plain to-do or task that is not an issue. File a bug or record new work to be tracked. Find out why something fails and write it up as an issue. Continue or pick up work on an issue."),
        applies_to: &[CoreNodeType::Issue.as_str(), CoreNodeType::Checkbox.as_str()],
        offered_for: &[CoreNodeType::Issue.as_str()],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/completing-an-issue.md"),
    },
    SkillSeed {
        // Editing an Issue
        //
        // The change to an issue that exists: its text, its checklist, its
        // priority, its assignee, or cancelling it. Edited in place so its
        // id and links survive.
        id: EDITING_AN_ISSUE_SKILL_ID,
        title: "Editing an Issue",
        use_for: "Change a filed issue's priority or assignee, retitle it, or cancel it.",
        tools: &["search_nodes", "get_node", "get_node_context", "update_node", "create_node", "create_relationship", "update_task_status", "route_clarify"],
        // A find, a read, the change, and a repair.
        max_iterations: 8,
        // Its `not_for` is ordered as measured. "rename the to-do to buy oat
        // milk" ranks this skill above every tool skill unless the plain
        // to-do is named, and named anywhere but second it fails to lower
        // that score or lets this skill take "mark the export issue done"
        // from Completing an Issue. "or keeps going wrong" keeps "find out
        // why the sync keeps dropping edits" with Diagnosing a Bug, which
        // holds it by a narrow margin.
        not_for: Some("It won't let me mark an issue done. Rename or change a plain to-do. Find out why something fails or keeps going wrong. Pick up, continue or close out an issue. Write requirements or a spec."),
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Header.as_str(),
            CoreNodeType::Text.as_str(),
            CoreNodeType::Person.as_str(),
        ],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/editing-an-issue.md"),
    },
    SkillSeed {
        // Recording a Decision
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c13",
        title: "Recording a Decision",
        use_for: "Record an architecture or design decision the team has made: the choice, the alternatives rejected and the reasons. Also supersede an earlier decision with a new one.",
        tools: &["create_node", "update_node", "create_relationship", "search_nodes", "get_node", "create_task", "route_clarify"],
        max_iterations: 12,
        not_for: Some("Pick up, continue or close out an issue, or mark it done. Write requirements or a spec. Find out why something fails."),
        applies_to: &[
            CoreNodeType::Decision.as_str(),
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Decision.as_str()],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/recording-a-decision.md"),
    },
    SkillSeed {
        // Authoring a Skill (ADR-093 §2)
        //
        // The sibling of Play Authoring: what a skill can be, a `use_for`
        // that will be found, the body's shape, when to link a schema, and
        // looking for an existing skill first.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c14",
        title: "Authoring a Skill",
        use_for: "Write or change a skill: an instruction, a procedure or a convention the agent finds and follows later. Use when the user wants to save how something is done, teach the agent a procedure or a team rule, or change what a skill says.",
        tools: &["search_skills", "create_node", "update_node", "create_relationship", "update_relationship", "search_nodes", "get_node"],
        max_iterations: 8,
        not_for: None,
        applies_to: &[CoreNodeType::Skill.as_str(), CoreNodeType::Text.as_str()],
        offered_for: &[CoreNodeType::Skill.as_str()],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/skill-authoring.md"),
    },
    SkillSeed {
        // Diagnosing a Bug
        //
        // Attached to nothing: a defect typed in by hand arrives with no
        // reproduction and no cause, which is what the procedure supplies
        // before the work is shaped. Adapted from
        // `diagnosing-bugs` (mattpocock/skills, MIT).
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1c",
        title: "Diagnosing a Bug",
        use_for: "Explain why a program fails: reproduce the failure, narrow it to the smallest failing case, and find its root cause by testing one hypothesis at a time. Use when the user asks why something crashes, what is causing a failure or regression, or to track down a root cause.",
        tools: &["search_nodes", "get_node", "get_node_context", "create_node", "create_relationship", "create_task", "route_clarify"],
        max_iterations: 24,
        not_for: Some("File or record a bug report as an issue."),
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Decision.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Header.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/diagnosing-a-bug.md"),
    },
    SkillSeed {
        // Prototyping
        //
        // Attached to "Specs by status": a design question that running
        // code answers comes up while a spec is written, and its answer is
        // a decision the spec links. Adapted from `prototype`
        // (mattpocock/skills, MIT).
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1d",
        title: "Prototyping",
        use_for: "Build a quick throwaway prototype or spike to try candidate approaches and measure which one works, then discard it. Use when the user asks to prototype, spike or experiment with an approach to see whether it is feasible or faster.",
        tools: &["search_nodes", "get_node", "create_node", "create_relationship", "route_clarify"],
        max_iterations: 16,
        not_for: Some("Link or point one record at another."),
        applies_to: &[
            CoreNodeType::Decision.as_str(),
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[],
        attached_to: &[SPECS_BY_STATUS_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/prototyping.md"),
    },
    SkillSeed {
        // Researching
        //
        // Attached to "Decisions by status": a proposed decision is waiting
        // on facts, and the cited answer is what settles it. Adapted from
        // `research` (mattpocock/skills, MIT).
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1e",
        title: "Researching",
        use_for: "Look up an external technical fact in primary sources, such as a library's documentation, a standard or a licence, and cite the source of each claim. Use when the user asks to research what a library, standard or licence says.",
        tools: &["search_nodes", "search_semantic", "get_node", "create_node", "create_relationship", "route_clarify"],
        max_iterations: 16,
        not_for: Some("Write requirements or a spec."),
        applies_to: &[
            CoreNodeType::Decision.as_str(),
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Header.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[],
        attached_to: &[DECISIONS_BY_STATUS_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/researching.md"),
    },
    SkillSeed {
        // Deprecating and Migrating
        //
        // Attached to "Specs by status": the sequence it writes is a spec's
        // to carry, and Splitting a Spec into Issues, attached there too,
        // slices it. Adapted from `deprecation-and-migration`
        // (addyosmani/agent-skills, MIT).
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1f",
        title: "Deprecating and Migrating",
        use_for: "Deprecate, phase out or sunset an old API, data format or feature in software that has users: find who still uses it, move them to its replacement in stages, then remove it, with a rollback for every step.",
        tools: &["search_nodes", "get_node", "create_node", "create_relationship", "route_clarify"],
        max_iterations: 16,
        not_for: Some("Supersede a recorded decision, or merge or delete a record. Ask which tasks or records depend on something."),
        applies_to: &[
            CoreNodeType::Decision.as_str(),
            CoreNodeType::Spec.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[],
        attached_to: &[SPECS_BY_STATUS_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/deprecating-and-migrating.md"),
    },
    SkillSeed {
        // Shipping a Change
        //
        // Attached to "Ready to merge", the stage that precedes a release.
        // It runs no pipeline: what lands a change stays the team's own.
        // Adapted from `shipping-and-launch` (addyosmani/agent-skills, MIT).
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c20",
        title: "Shipping a Change",
        use_for: "Ship a reviewed code change to its users in stages with a rollback plan, and record how the launch went. Use when asked to ship, release, launch or roll out a code change.",
        tools: &["get_node_context", "get_node", "create_node", "update_node", "route_clarify"],
        max_iterations: 24,
        // A plain to-do renamed or rescheduled is a change too, and
        // "rename the to-do to buy oat milk" ranked this skill above every
        // tool skill until its `not_for` named one.
        not_for: Some("Rename, reschedule or change a plain to-do or task. Write or change a skill or an instruction."),
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Issue.as_str()],
        attached_to: &[READY_TO_MERGE_QUERY_ID],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/shipping-a-change.md"),
    },
    SkillSeed {
        // Instrumenting a Change
        //
        // Attached to nothing: what to log and measure is written as
        // criteria on an issue before it is built. Adapted from
        // `observability-and-instrumentation` (addyosmani/agent-skills, MIT).
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c21",
        title: "Instrumenting a Change",
        use_for: "Decide what logging, metrics and tracing a code change needs so that its behaviour can be observed: what to log, which error rate and latency to measure, where a trace is needed. Use when asked what to log, measure, monitor or trace for a change.",
        tools: &["get_node_context", "get_node", "create_node", "route_clarify"],
        max_iterations: 12,
        not_for: Some("Get a bug or a finding tracked as work, or recorded as an issue."),
        applies_to: &[
            CoreNodeType::Issue.as_str(),
            CoreNodeType::Checkbox.as_str(),
            CoreNodeType::Text.as_str(),
        ],
        offered_for: &[CoreNodeType::Issue.as_str()],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/instrumenting-a-change.md"),
    },
    SkillSeed {
        // Setting Up Agents and Repositories
        //
        // Applies to the software project: linking a checkout to its project
        // is the step that writes to the graph, and the coding plugins find
        // the project by its repository link. The other steps install or
        // configure on the user's machine, which the local agent cannot do,
        // so its rule forms hand the user the command to run. Reaching
        // NodeSpace the first time is not here: an agent cannot fetch a
        // skill before it reaches NodeSpace.
        //
        // The title names no "NodeSpace": skill search is cosine over the
        // title and description, and that word in the title drew "put this
        // document into NodeSpace" from Bulk Import. The description leads
        // with linking a repository, which a procedure otherwise lost to
        // Researching in its lane.
        id: "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c23",
        title: "Setting Up Agents and Repositories",
        use_for: "Link a code repository to its software project, and set NodeSpace up for the user's agents: see which coding agents have the NodeSpace skill and install it, connect a desktop chat app, and choose the default database.",
        tools: &["search_nodes", "get_node", "update_node", "create_node", "route_clarify"],
        max_iterations: 12,
        not_for: None,
        applies_to: &[CoreNodeType::SoftwareProject.as_str()],
        offered_for: &[],
        attached_to: &[],
        role: SkillRole::Procedure,
        body: include_str!("seeds/skills/setting-up-agents-and-repositories.md"),
    },
];

/// `SCHEMA_RULES` entries deliberately NOT included in the Schema Creation
/// skill's body — the in-app agent prompt — with the reason recorded inline.
///
/// A rule can be registered in [`crate::skill_rules::SCHEMA_RULES`] and
/// rendered into the shipped `SKILL.md` prose without ever reaching this
/// function, meaning the in-app local agent never sees it even though the
/// external shell agent does. That happened once for real (`DELETE_A_SCHEMA`
/// during review of the PR that added it) before anything caught it.
///
/// `schema_rules_are_wired_or_explicitly_excluded` (below) checks every
/// `SCHEMA_RULES` entry against the Schema Creation skill's body and
/// requires each miss to be named here. A hand-maintained exclusion list is
/// itself a drift source, but the alternative already produced a shipped
/// defect: an omission from this list is visible in review, where an
/// omission from the body alone was not.
///
/// All five entries below are field/enum **shape** rules that ADR-064 says
/// belong on `create_schema`'s own tool-schema descriptions
/// (`local_agent/tools.rs`) instead of the prompt, to stop the schema and the
/// prompt from being two independently-maintained copies of the same rule
/// (the `coreValues`/`core_values` casing contradiction ADR-064 records is
/// exactly that drift). The model reads the tool schema immediately before
/// calling `create_schema`, so shape rules belong there rather than in prose
/// interpolated earlier in the prompt. All five now have that tool-schema
/// coverage: `enum-edge-fields`'s content (coreValues, closed vocabulary,
/// reserved relationship names) lives on the `edgeFields` property of
/// `relationships` items in both `def_create_schema()` and
/// `def_update_schema()`.
#[cfg(test)]
const SCHEMA_RULES_NOT_IN_PROMPT: &[&str] = &[
    // Field-naming shape: stated on create_schema's own field description.
    "no-name-title-field",
    // Field-source discipline: not an argument shape, but paired here with
    // the other four per ADR-064's "argument shape lives on the tool schema"
    // grouping rather than getting a sixth, one-off list.
    "fields-from-request-only",
    // title_template/field pairing: stated on create_schema's title_template
    // description.
    "name-placeholder-exception",
    // Enum value/label casing: stated on create_schema's enum field
    // description.
    "enum-format",
    // Edge field shape (coreValues, closed vocabulary, reserved relationship
    // names): stated on the `edgeFields` property of `relationships` items in
    // both create_schema's and update_schema's tool schema
    // (packages/agent/src/local_agent/tools.rs).
    "enum-edge-fields",
];

/// The built-in skill seeds, one per row of [`SKILL_SEEDS`], in table order.
pub fn seed_skill_nodes() -> Vec<NodeTemplate> {
    SKILL_SEEDS.iter().map(SkillSeed::template).collect()
}

/// Link each built-in skill to the schemas its row names, through
/// `applies_to`, and to the seeded nodes it is handed over with, through
/// `attached_to`.
///
/// Runs after the skills are seeded, on every open. The `applies_to` links
/// are reasserted each time: one that was removed is made again, and a link
/// the row marks gets its `offered` mark back. The
/// `attached_to` links follow the rule every other seeded aspect follows
/// (ADR-072): one the user deleted stays deleted, a shipped change to them is
/// put to the user as pending when they edited them, and a reset of the skill
/// restores them ([`NodeService::reconcile_seeded_links`]).
pub async fn link_seeded_skills(node_service: &NodeService) -> Result<(), NodeServiceError> {
    link_applies_to(node_service).await?;
    node_service
        .reconcile_seeded_links(&shipped_attached_to())
        .await
}

/// What every built-in skill ships attached to, a skill with none included so
/// that a shipped change removing its last link reaches an existing database.
pub fn shipped_attached_to() -> Vec<ShippedLinks<'static>> {
    SKILL_SEEDS
        .iter()
        .map(|seed| ShippedLinks {
            skill_id: seed.id,
            targets: seed.attached_to,
        })
        .collect()
}

/// What the built-in skill `skill_id` ships attached to. `None` when no
/// built-in skill has that id.
pub fn shipped_attached_to_for(skill_id: &str) -> Option<ShippedLinks<'static>> {
    shipped_attached_to()
        .into_iter()
        .find(|links| links.skill_id == skill_id)
}

/// Make the `applies_to` links each seed's row names, with the `offered` mark
/// on the ones its `offered_for` names.
async fn link_applies_to(node_service: &NodeService) -> Result<(), NodeServiceError> {
    let linked: Vec<&SkillSeed> = SKILL_SEEDS
        .iter()
        .filter(|seed| !seed.applies_to.is_empty())
        .collect();
    let skill_ids: Vec<String> = linked.iter().map(|seed| seed.id.to_string()).collect();
    let existing = node_service
        .store()
        .get_edge_targets_by_source(&skill_ids, SKILL_APPLIES_TO)
        .await
        .map_err(NodeServiceError::from_store)?;
    let marked = node_service
        .store()
        .get_flagged_edge_targets(SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED)
        .await
        .map_err(NodeServiceError::from_store)?;
    let has = |links: &HashMap<String, Vec<String>>, seed: &SkillSeed, target: &str| {
        links
            .get(seed.id)
            .is_some_and(|targets| targets.iter().any(|t| t == target))
    };

    for seed in linked {
        for target_id in seed.applies_to {
            let offered = seed.offered_for.contains(target_id);
            let edge = if offered {
                serde_json::json!({ SKILL_APPLIES_TO_OFFERED: true })
            } else {
                serde_json::json!({})
            };
            // One link that fails does not cost the other skills theirs.
            let written = if !has(&existing, seed, target_id) {
                node_service
                    .create_relationship(seed.id, SKILL_APPLIES_TO, target_id, edge)
                    .await
                    .map(|_| ())
            } else if offered && !has(&marked, seed, target_id) {
                // The mark is reasserted as the link is. An unmarked shipped
                // link is left as it stands, so a mark the user set stays.
                mark_link(node_service, seed.id, target_id).await
            } else {
                continue;
            };
            if let Err(e) = written {
                tracing::warn!(skill = seed.title, target = target_id, error = %e, "Failed to link a seeded skill");
            }
        }
    }
    Ok(())
}

/// Set the `offered` mark on the existing `applies_to` link from `skill_id`
/// to `target_id`. An update replaces the edge's properties whole, so the
/// mark is written into what the edge already holds and nothing else on it is
/// lost.
async fn mark_link(
    node_service: &NodeService,
    skill_id: &str,
    target_id: &str,
) -> Result<(), NodeServiceError> {
    let stored = node_service
        .store()
        .get_relationship_record(skill_id, target_id, SKILL_APPLIES_TO)
        .await
        .map_err(NodeServiceError::from_store)?
        .map(|record| record.properties);
    let mut properties = match stored {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    properties.insert(
        SKILL_APPLIES_TO_OFFERED.to_string(),
        serde_json::Value::Bool(true),
    );
    node_service
        .update_relationship_properties(
            skill_id,
            SKILL_APPLIES_TO,
            target_id,
            serde_json::Value::Object(properties),
        )
        .await
}

/// The guidance of the built-in skill with node id `skill_id`, for an agent
/// outside the app, when `stored` (the skill's guidance as the graph holds
/// it) is still what the seed installs.
///
/// `None` when no built-in skill has that id, or when the stored guidance
/// differs from the seed's in any line: a user who edited, added to or cut
/// from a built-in skill is served what they wrote. The stored text itself
/// decides, not a flag beside it, so no way of changing the guidance can be
/// missed.
pub fn external_skill_body(skill_id: &str, stored: &str) -> Option<String> {
    // A body is parsed into nodes and rendered back, which keeps every
    // line and may change the blank lines between them.
    fn lines(markdown: &str) -> impl Iterator<Item = &str> {
        markdown
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty())
    }
    let seed = SKILL_SEEDS.iter().find(|seed| seed.id == skill_id)?;
    lines(stored)
        .eq(lines(&seed.template().markdown_content))
        .then(|| seed.external_body())
}

/// The built-in tool seeds, one per [`crate::local_agent::tools::Tool`], in
/// registry order.
///
/// Each template produces one `tool-native` node bridging graph storage to a
/// deterministic Rust handler, under the tool's fixed id. Fields:
/// - `handler`: stable key into the handler registry (matches `Tool::name()`)
/// - `description`: embedded for semantic tool discovery
/// - `parameter_schema`: typed JSON Schema the model uses when calling the tool
/// - `enabled`: `true`; a native tool is offered whatever it says
/// - `cli_command`: the `nodespace` command that does the same thing, for a
///   tool that has one
pub fn seed_tool_nodes() -> Vec<NodeTemplate> {
    use crate::local_agent::tools::Tool;
    Tool::ALL
        .iter()
        .map(|tool| {
            let def = tool.definition();
            let mut root_properties = serde_json::json!({
                "handler": def.name,
                "description": def.description,
                "parameter_schema": def.parameters_schema,
                "enabled": true,
            });
            if let Some(command) = tool.cli_command() {
                root_properties["cli_command"] = serde_json::json!(command);
            }
            NodeTemplate {
                id: tool.seed_id().to_string(),
                title: def.name.clone(),
                root_node_type: CoreNodeType::ToolNative.as_str().to_string(),
                root_properties,
                child_node_type: None,
                tier: SeedTier::System,
                markdown_content: String::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use nodespace_core::markdown::prepare_nodes_from_template;

    use super::*;

    fn tmpl_skill(tmpl: &NodeTemplate) -> SkillFields {
        SkillFields::from_properties(&tmpl.root_properties)
            .unwrap_or_else(|e| panic!("seed '{}' must decode as a skill: {e}", tmpl.title))
    }

    fn tmpl_tool_whitelist(tmpl: &NodeTemplate) -> Vec<String> {
        tmpl_skill(tmpl).tool_whitelist
    }

    /// The seeded body of the skill titled `title`, rule includes resolved.
    fn skill_body(title: &str) -> String {
        seed_skill_nodes()
            .into_iter()
            .find(|s| s.title == title)
            .unwrap_or_else(|| panic!("no seeded skill titled {title:?}"))
            .markdown_content
    }

    /// The include markers a seed body carries, by rule id.
    fn included_rule_ids(body: &str) -> Vec<&str> {
        body.split("<!-- include: ")
            .skip(1)
            .filter_map(|rest| rest.split(" -->").next())
            .collect()
    }

    /// A skill body is the file's text: plain Markdown with no frontmatter,
    /// every rule it includes is a real one, and it opens with its guidance
    /// rather than a heading, for either audience.
    ///
    /// A leading `# <Name> Guidance` became the skill's only direct child,
    /// repeating the skill's own name where a user reads it as a second skill.
    /// The name and purpose are already shown with the body wherever it is
    /// read.
    #[test]
    fn skill_bodies_are_plain_markdown_files_whose_includes_resolve() {
        for seed in SKILL_SEEDS {
            assert!(
                !seed.body.starts_with("---"),
                "{} starts with frontmatter",
                seed.title
            );
            // Panics on an include that names no rule.
            for (audience, resolved) in [
                ("local agent", seed.template().markdown_content),
                ("external agent", seed.external_body()),
            ] {
                assert!(
                    !resolved.contains("<!--"),
                    "{} has an unresolved include marker for the {audience}",
                    seed.title
                );
                assert!(
                    !resolved.trim_start().starts_with('#'),
                    "{} opens with a heading for the {audience}",
                    seed.title
                );
            }
        }
    }

    /// No skill shows a child that repeats its name.
    #[test]
    fn no_seed_skill_child_repeats_the_skills_name() {
        for seed in seed_skill_nodes() {
            let nodes = prepare_nodes_from_template(&seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            for child in &nodes[1..] {
                let text = child.content.trim_start_matches('#').trim();
                assert!(
                    !text.starts_with(seed.title.as_str()),
                    "skill {:?} has a child that opens with its own name: {:?}",
                    seed.title,
                    child.content
                );
            }
        }
    }

    /// Every interaction rule and every procedure rule is included by at
    /// least one seed skill or resident guidance section.
    ///
    /// A rule is registered in a table and published by an include marker in
    /// a body, and nothing ties the two: `relationship-reverse-traversal` was
    /// registered and included nowhere, so neither audience was ever shown
    /// it. One marker serves both audiences, so a rule a body includes
    /// reaches the local agent in its tool form and an agent outside the app
    /// in its CLI form. A rule a resident guidance section includes, such as
    /// `node-reference-link`, reaches the local agent in every turn, and an
    /// agent outside the app through its region of the shipped `SKILL.md`;
    /// that region is a `GeneratedRegion` in `packages/cli/examples/
    /// gen_skill_md.rs`, which a guidance-only rule needs as well.
    ///
    /// Schema rules have their own check,
    /// `schema_rules_are_wired_or_explicitly_excluded`, which also allows the
    /// ones [`SCHEMA_RULES_NOT_IN_PROMPT`] names.
    #[test]
    fn every_interaction_and_procedure_rule_reaches_a_seed_skill() {
        let included: std::collections::HashSet<&str> = SKILL_SEEDS
            .iter()
            .map(|seed| seed.body)
            .chain(
                crate::prompt_assembler::GUIDANCE_SEEDS
                    .iter()
                    .map(|seed| seed.body),
            )
            .flat_map(included_rule_ids)
            .collect();

        let registered = crate::skill_rules::INTERACTION_RULES
            .iter()
            .map(|r| r.id)
            .chain(crate::skill_rules::PROCEDURE_RULES.iter().map(|r| r.id));
        let unreached: Vec<&str> = registered.filter(|id| !included.contains(id)).collect();

        assert!(
            unreached.is_empty(),
            "these rules are registered in skill_rules.rs but no seed skill or guidance section \
             includes them, so no agent is ever shown them: {}. Include each in the body of the \
             skill it belongs to (packages/agent/src/seeds/skills/), or delete the rule.",
            unreached.join(", ")
        );
    }

    /// Every built-in skill that has an agent write a pull request or a
    /// commit into the issue's `pull_request` or `commits` field, or read
    /// one from it, is a skill in which the agent then names it in a note, a
    /// finding or a message to the user. Each includes the one rule that says
    /// to write it as a link to its page on the code host, so the reader is
    /// not left to work out which repository a bare number or hash is in.
    #[test]
    fn every_skill_that_handles_pull_requests_or_commits_links_them() {
        let mut handles = Vec::new();
        for seed in SKILL_SEEDS {
            let mut reaches = false;
            for (audience, resolved) in [
                ("local agent", seed.template().markdown_content),
                ("external agent", seed.external_body()),
            ] {
                if !(resolved.contains("pull_request") || resolved.contains("commits")) {
                    continue;
                }
                reaches = true;
                assert!(
                    resolved.contains(crate::skill_rules::CODE_HOST_LINK.imperative),
                    "{} names a pull request or a commit for the {audience} but does not \
                     include `code-host-link`",
                    seed.title
                );
            }
            if reaches {
                handles.push(seed.title);
            }
        }
        handles.sort_unstable();
        assert_eq!(
            handles,
            [
                "Addressing Review Findings",
                "Completing an Issue",
                "Implementing an Issue",
                "Reviewing an Issue",
            ],
            "the skills that handle a pull request or a commit changed; check each one \
             includes `code-host-link`"
        );
    }

    /// `body` without the value of each `"action_type"` key. A play rule's
    /// action types (`update_node`, `create_node`) are spelled like the local
    /// agent's tools and are not them: they are part of the rule payload both
    /// audiences write.
    fn without_action_types(body: &str) -> String {
        const KEY: &str = "\"action_type\": \"";
        let mut out = String::with_capacity(body.len());
        let mut rest = body;
        while let Some(at) = rest.find(KEY) {
            out.push_str(&rest[..at + KEY.len()]);
            let value = &rest[at + KEY.len()..];
            rest = &value[value.find('"').unwrap_or(value.len())..];
        }
        out.push_str(rest);
        out
    }

    /// What an agent outside the app is served names nothing it cannot use:
    /// none of the local agent's tools, and none of the prompt blocks only
    /// the local agent is shown.
    ///
    /// A body's own prose is shared by both audiences, so a tool named there
    /// reaches the external rendering unchanged. A step that has to name how
    /// it is done belongs in a rule, which has a form for each audience.
    #[test]
    fn a_skill_served_to_an_external_agent_names_no_in_app_tool() {
        let tools: Vec<&str> = crate::local_agent::tools::Tool::ALL
            .iter()
            .map(|t| t.name())
            .collect();
        let prompt_blocks = ["MENTIONED ENTITIES", "EXISTING SCHEMAS"];

        let mut leaks = Vec::new();
        for seed in SKILL_SEEDS {
            let body = without_action_types(&seed.external_body());
            for token in body.split(|c: char| !c.is_alphanumeric() && c != '_') {
                if tools.contains(&token) {
                    leaks.push(format!("{} names the tool `{token}`", seed.title));
                }
            }
            for block in prompt_blocks {
                if body.contains(block) {
                    leaks.push(format!("{} names the prompt block {block:?}", seed.title));
                }
            }
            assert!(
                body.contains("nodespace "),
                "{} tells an external agent nothing it can run: its rendering names no \
                 `nodespace` command",
                seed.title
            );
        }
        leaks.sort();
        leaks.dedup();

        assert!(
            leaks.is_empty(),
            "the external rendering of these skills names something only the local agent \
             has:\n{}\nMove the step into a rule fragment (packages/agent/src/seeds/rules/) \
             whose `skill-md` form names the CLI command instead.",
            leaks.join("\n")
        );
    }

    /// A skill's description is served beside its body, and is not rendered
    /// per audience: it is the stored, embedded text retrieval is tuned on, so
    /// rewording one moves that skill's score on every request. Graph
    /// Editing's names `update_task_status`, and an agent outside the app
    /// reads that name in the fetch's `description` line. Its body gives the
    /// CLI command for the same step.
    ///
    /// Pinned so the exception stays at one: a description added or reworded
    /// to name a tool fails here.
    #[test]
    fn only_graph_editings_description_names_an_in_app_tool() {
        let tools: Vec<&str> = crate::local_agent::tools::Tool::ALL
            .iter()
            .map(|t| t.name())
            .collect();
        let naming_a_tool: Vec<&str> = SKILL_SEEDS
            .iter()
            .filter(|seed| {
                seed.use_for
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|token| tools.contains(&token))
            })
            .map(|seed| seed.title)
            .collect();
        assert_eq!(naming_a_tool, vec!["Graph Editing"]);
    }

    /// A built-in skill is looked up for an external fetch by its node id,
    /// and rendered for it only while its stored guidance is the seed's.
    #[test]
    fn external_skill_body_is_served_for_a_seed_whose_guidance_is_untouched() {
        for seed in SKILL_SEEDS {
            let stored = seed.template().markdown_content;
            assert_eq!(
                external_skill_body(seed.id, &stored),
                Some(seed.external_body()),
                "{}",
                seed.title
            );
            // Parsing into nodes and rendering back may change blank lines.
            let respaced = stored.replace("\n\n", "\n");
            assert_eq!(
                external_skill_body(seed.id, &respaced),
                Some(seed.external_body()),
                "{}",
                seed.title
            );

            // Edited, added to, or cut: the user's text is theirs.
            let added = format!("{stored}\n\nOur team archives instead of deleting.");
            assert_eq!(external_skill_body(seed.id, &added), None, "{}", seed.title);
            let cut: String = stored.lines().skip(1).collect::<Vec<_>>().join("\n");
            assert_eq!(external_skill_body(seed.id, &cut), None, "{}", seed.title);
        }
        assert_eq!(external_skill_body("not-a-seeded-skill", "anything"), None);
    }

    /// Relationship Management carries the direction rule and the
    /// reverse-traversal rule from their shared fragments, so each audience
    /// reads them in its own vocabulary.
    #[test]
    fn relationship_rules_reach_both_audiences_from_one_fragment() {
        let seed = SKILL_SEEDS
            .iter()
            .find(|s| s.title == "Relationship Management")
            .expect("Relationship Management must be seeded");
        let local = seed.template().markdown_content;
        let external = seed.external_body();

        for rule in [
            crate::skill_rules::RELATIONSHIP_DIRECTION,
            crate::skill_rules::RELATIONSHIP_REVERSE_TRAVERSAL,
        ] {
            assert!(local.contains(rule.imperative), "{} (local)", rule.id);
            assert!(external.contains(rule.prose), "{} (external)", rule.id);
        }
        assert!(local.contains("from_id is the record that ACTS"), "{local}");
        assert!(
            external.contains("`--from` is the record that ACTS"),
            "{external}"
        );
    }

    /// Every `SCHEMA_RULES` entry must either reach the in-app agent prompt
    /// (the Schema Creation skill's body) or be named in
    /// [`SCHEMA_RULES_NOT_IN_PROMPT`] with a reason.
    ///
    /// This is a distinct guard from
    /// `packages/cli/tests/it/skill_md_generation.rs`'s
    /// `every_schema_rule_reaches_the_skill`, which only checks that
    /// `rule.prose` reaches the shipped `SKILL.md` — the external shell
    /// agent's surface. Neither that test nor the `prompt_assembly_snapshot`
    /// golden can catch a rule that never reaches that body: an unwired
    /// rule never enters the rendered prompt, so the golden never changes,
    /// and the SKILL.md test only ever looks at the other renderer's output.
    /// `DELETE_A_SCHEMA` shipped exactly that gap once for real before this
    /// test existed — registered, rendered into SKILL.md, and never
    /// included there, so the in-app local agent (holding both
    /// `create_schema` and `delete_node`) never saw it.
    #[test]
    fn schema_rules_are_wired_or_explicitly_excluded() {
        let prompt = skill_body("Schema Creation");

        let mut unaccounted = Vec::new();
        let mut wrongly_excluded = Vec::new();

        for rule in crate::skill_rules::SCHEMA_RULES {
            let wired = prompt.contains(rule.imperative);
            let excluded = SCHEMA_RULES_NOT_IN_PROMPT.contains(&rule.id);

            if wired && excluded {
                // A rule can't be both interpolated into the prompt and
                // recorded as prose-only — the exclusion list would be
                // actively wrong, not merely stale.
                wrongly_excluded.push(rule.id);
            } else if !wired && !excluded {
                unaccounted.push(rule.id);
            }
        }

        assert!(
            wrongly_excluded.is_empty(),
            "these SCHEMA_RULES entries are BOTH included in \
             seeds/skills/schema-creation.md AND listed in SCHEMA_RULES_NOT_IN_PROMPT: {}. \
             Remove them from SCHEMA_RULES_NOT_IN_PROMPT — it must only name rules that \
             are prose-only by design.",
            wrongly_excluded.join(", ")
        );

        assert!(
            unaccounted.is_empty(),
            "these SCHEMA_RULES entries are neither included in \
             seeds/skills/schema-creation.md (the in-app agent prompt) nor listed in \
             SCHEMA_RULES_NOT_IN_PROMPT (packages/agent/src/skill_pipeline.rs): {}. \
             Either include each one in that body, or — \
             if the omission is deliberate, e.g. a field/enum shape rule that belongs on \
             create_schema's own tool schema per ADR-064 — add it to \
             SCHEMA_RULES_NOT_IN_PROMPT with a comment explaining why.",
            unaccounted.join(", ")
        );
    }

    #[test]
    fn seed_skills_have_valid_properties() {
        let seeds = seed_skill_nodes();
        assert_eq!(seeds.len(), 35, "Should have 35 seed skills");

        for seed in &seeds {
            assert!(!seed.title.is_empty());
            // Decoding also rejects a non-positive max_iterations.
            let skill = tmpl_skill(seed);
            assert!(
                !skill.use_for.is_empty(),
                "Skill '{}' must have a non-empty use_for",
                seed.title
            );
            assert!(
                !skill.tool_whitelist.is_empty(),
                "Skill '{}' must have tools",
                seed.title
            );
            assert!(
                !seed.markdown_content.is_empty(),
                "Skill '{}' must have non-empty markdown_content (instructions for the model)",
                seed.title
            );
        }
    }

    /// The Node Creation skill must tell the model what to do with a user value
    /// that no listed schema field covers.
    ///
    /// Without this, the guidance only ever covered values that MATCH a listed
    /// field, and a supplied particular with no home was silently discarded
    /// while the user was told the record saved — the agent-matrix scenario-4
    /// failure ("replacement cost 2400" against a schema with no cost field,
    /// where the model replied that the schema "does not currently support
    /// logging replacement costs" and persisted zero properties). Storage
    /// accepts undeclared keys (proved by
    /// `core/tests/it/create_node_property_persistence_test.rs`), so this gap was
    /// purely in what the model was told.
    #[test]
    fn node_creation_guidance_covers_values_with_no_matching_field() {
        let seeds = seed_skill_nodes();
        let node_creation = seeds
            .iter()
            .find(|s| s.title == "Node Creation")
            .expect("Node Creation skill must exist");
        let md = &node_creation.markdown_content;

        assert!(
            md.contains("VALUES WITH NO MATCHING FIELD"),
            "Node Creation guidance must address values the listed fields don't cover"
        );
        // The two failure modes actually observed, both named explicitly so a
        // future reword that drops either one fails here rather than in an eval.
        assert!(
            md.contains("NEVER drop the value silently"),
            "guidance must forbid discarding an unmatched value"
        );
        // Pins the RULE, not the quoted symptom: a reword that keeps the
        // prohibition but drops the exact phrase should still pass.
        assert!(
            md.contains("NEVER drop the value silently") && md.contains("refuses the call"),
            "guidance must forbid discarding a value and say what happens to the call"
        );
        // Adding the field is the user's decision (ADR-112 section 11), not a
        // schema round-trip the model takes on its own.
        assert!(
            md.contains("NEVER call create_schema or update_schema to add the field yourself"),
            "guidance must keep the model from adding the field itself"
        );
        let whitelist = tmpl_tool_whitelist(node_creation);
        assert!(
            !whitelist.contains(&"create_schema".to_string())
                && !whitelist.contains(&"update_schema".to_string()),
            "whitelist must not offer a schema escape hatch the guidance forbids"
        );
    }

    /// The Relationship Management and Organization guidance
    /// taught `relation_type` at three call sites while `create_relationship`
    /// and `get_related_nodes` both require `relationship_type` -- a model
    /// that trusted the guidance it was just shown got rejected outright by
    /// `#[serde(deny_unknown_fields)]`. Pins BOTH sides of the same rule
    /// `both_surfaces_agree_on_the_undeclared_key_rule` above pins for Node
    /// Creation: the guidance text names the same parameter the tool schema
    /// actually requires, so a future reword of either side that
    /// reintroduces the mismatch fails here instead of in an eval.
    #[test]
    fn relationship_guidance_teaches_the_real_parameter_name() {
        let seeds = seed_skill_nodes();
        let relationship_md = &seeds
            .iter()
            .find(|s| s.title == "Relationship Management")
            .expect("Relationship Management skill must exist")
            .markdown_content;
        let organization_md = &seeds
            .iter()
            .find(|s| s.title == "Organization")
            .expect("Organization skill must exist")
            .markdown_content;

        let create_relationship_schema = crate::local_agent::tools::Tool::CreateRelationship
            .definition()
            .parameters_schema;
        let required = create_relationship_schema["required"]
            .as_array()
            .expect("create_relationship must declare required parameters");
        let real_param_name = required
            .iter()
            .filter_map(|v| v.as_str())
            .find(|s| s.contains("relationship"))
            .expect("create_relationship's required list must name the relationship-type param");

        for (skill_name, md) in [
            ("Relationship Management", relationship_md),
            ("Organization", organization_md),
        ] {
            assert!(
                md.contains(real_param_name),
                "{skill_name} guidance must teach the tool's actual parameter name \
                 ({real_param_name:?}), got: {md}"
            );
            assert!(
                !md.contains("relation_type"),
                "{skill_name} guidance must not teach `relation_type` -- \
                 create_relationship/get_related_nodes require `relationship_type` \
                 and reject unknown fields, got: {md}"
            );
        }
    }

    /// The same rule must hold on the tool schema itself, which is what the
    /// model sees when routing lands on a skill other than Node Creation.
    #[test]
    fn create_node_tool_description_says_an_undeclared_key_is_refused() {
        let def = crate::local_agent::tools::Tool::CreateNode.definition();
        let props = def.parameters_schema["properties"]["field_values"]["description"]
            .as_str()
            .expect("field_values field must document itself");
        assert!(
            props.contains("is refused"),
            "create_node must say an undeclared key is refused, got: {props}"
        );
        for stale in ["stored as given", "Not limited to the listed fields"] {
            assert!(
                !props.contains(stale),
                "create_node must not say extra keys are kept ({stale:?}), got: {props}"
            );
        }
    }

    /// Both surfaces state the SAME rule, so neither can be reworded into
    /// contradicting the other while its own test stays green.
    ///
    /// The rule is duplicated deliberately: routing does not always land on
    /// Node Creation, and on those turns the tool schema is the only surface
    /// carrying it. Deliberate duplication silently becomes divergence without
    /// something pinning the two together.
    ///
    /// The rule is ADR-112 section 11: a key the type does not declare is
    /// refused, on every type; the agent tells the user which value was
    /// refused, offers the field as a separate request, and does not add the
    /// field itself.
    #[test]
    fn both_surfaces_agree_on_the_undeclared_key_rule() {
        let node_creation_md = seed_skill_nodes()
            .into_iter()
            .find(|s| s.title == "Node Creation")
            .expect("Node Creation skill must exist")
            .markdown_content;
        let tool_desc = crate::local_agent::tools::Tool::CreateNode
            .definition()
            .parameters_schema["properties"]["field_values"]["description"]
            .as_str()
            .expect("field_values field must document itself")
            .to_string();

        for (surface, text) in [
            ("skill find", &node_creation_md),
            ("create_node tool schema", &tool_desc),
        ] {
            let text = text.to_lowercase();
            for part in [
                "refused",
                "which value was refused",
                "offer to add the field to the type as a separate request",
                "add the field yourself",
            ] {
                assert!(
                    text.contains(part),
                    "{surface} must state the undeclared-key rule, missing {part:?}, got: {text}"
                );
            }
            // Polarity: every mention of adding the field yourself is the
            // prohibition, so a surface flipped to "do add the field yourself"
            // fails here although the words are still present.
            let phrase = "add the field yourself";
            let mut seen = 0;
            for (at, _) in text.match_indices(phrase) {
                seen += 1;
                let before = &text[..at];
                assert!(
                    before.ends_with("do not ")
                        || before.ends_with("never call create_schema or update_schema to "),
                    "{surface} must forbid adding the field itself, got: {text}"
                );
            }
            assert!(
                seen > 0,
                "{surface} must say the model does not add the field itself"
            );
            for stale in ["custom", "org", "plugin"].map(|p| format!("{p}:")) {
                assert!(
                    !text.contains(&stale),
                    "{surface} must not teach a prefix ({stale:?}), got: {text}"
                );
            }
        }
    }

    #[test]
    fn seed_skill_template_produces_skill_node() {
        let seeds = seed_skill_nodes();
        for seed in &seeds {
            let nodes = prepare_nodes_from_template(seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            assert!(
                !nodes.is_empty(),
                "Template '{}' produced no nodes",
                seed.title
            );
            let root = &nodes[0];
            assert_eq!(root.node_type, "skill");
            assert_eq!(root.id.len(), 36, "Node ID should be a UUID");
            assert_eq!(root.id.chars().filter(|c| *c == '-').count(), 4);
            assert_eq!(root.content, seed.title);
        }
    }

    /// Skill guidance children must come out as real markdown types (`text`,
    /// `header`, ...), not the retired `prompt` type — the entire point of
    /// `child_node_type: None` on every seed.
    #[test]
    fn seed_skill_children_are_real_markdown_types_not_prompt() {
        let seeds = seed_skill_nodes();
        for seed in &seeds {
            let nodes = prepare_nodes_from_template(seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            assert!(
                nodes.len() > 1,
                "Skill '{}' must have guidance children, not just the root",
                seed.title
            );

            let children = &nodes[1..];
            for child in children {
                assert_ne!(
                    child.node_type, "prompt",
                    "Skill '{}' child must not be typed 'prompt' — that type is retired; \
                     children must be ordinary markdown types",
                    seed.title
                );
                assert!(
                    matches!(child.node_type.as_str(), "header" | "text" | "code-block"),
                    "Skill '{}' child has unexpected node_type '{}' — expected 'header', \
                     'text', or 'code-block'",
                    seed.title,
                    child.node_type
                );
            }
        }
    }

    /// Skills whose guidance carries a worked JSON example must produce real
    /// `code-block` children, not JSON flattened into a prose `text` node.
    ///
    /// The seeding pipeline is a genuine markdown import — `prepare_nodes_from_markdown`
    /// turns ` ``` ` fences into `code-block` nodes — so an unfenced JSON example
    /// silently degrades to paragraph text. Fencing is what makes these examples
    /// round-trip as structured markdown (`render_subtree_markdown` re-emits each
    /// node's content verbatim, fence markers included).
    ///
    /// Neither seed carries a multi-line JSON example any more: both moved
    /// their worked example onto their tool's own description
    /// (`create_node`/`create_schema` in `local_agent/tools.rs`), per
    /// ADR-064 rule 1 and Finding 2 — the model reads the tool schema right
    /// before calling, so that is where the pattern it reproduces should
    /// live, not duplicated into the skill's prose too. This test now pins
    /// the negative: a future edit that re-adds a fenced JSON block to
    /// either skill's markdown_content should be a deliberate, reviewed
    /// choice, not a silent reintroduction of the duplication ADR-064
    /// removed.
    #[test]
    fn seed_skill_json_examples_produce_code_block_children() {
        // Neither seed carries a multi-line JSON worked example any more —
        // see the moved-to-tool-description note above. The rest use inline
        // code spans for short call shapes, which stay in `text`.
        let expected: &[(&str, usize)] = &[("Node Creation", 0), ("Schema Creation", 0)];

        for (title, want_blocks) in expected {
            let seed = seed_skill_nodes()
                .into_iter()
                .find(|s| s.title == *title)
                .unwrap_or_else(|| panic!("No seeded skill titled '{title}'"));
            let nodes = prepare_nodes_from_template(&seed)
                .unwrap_or_else(|e| panic!("Template '{title}' failed: {e:?}"));

            let code_blocks: Vec<&str> = nodes[1..]
                .iter()
                .filter(|n| n.node_type == "code-block")
                .map(|n| n.content.as_str())
                .collect();

            assert_eq!(
                code_blocks.len(),
                *want_blocks,
                "Skill '{title}' should produce {want_blocks} 'code-block' child(ren) from its \
                 fenced JSON example(s), got {}. Unfenced JSON is parsed as prose instead.",
                code_blocks.len()
            );

            for block in &code_blocks {
                assert!(
                    block.starts_with("```json"),
                    "Skill '{title}' code-block should keep its ```json fence verbatim so it \
                     round-trips as markdown, got: {}",
                    block.chars().take(40).collect::<String>()
                );
                let body = block
                    .trim_start_matches("```json")
                    .trim_end_matches("```")
                    .trim();
                serde_json::from_str::<serde_json::Value>(body).unwrap_or_else(|e| {
                    panic!("Skill '{title}' fenced example is not valid JSON: {e}\n{body}")
                });
            }
        }
    }

    // -- Skill whitelist / registry validation ---------------------------

    /// Every tool named in a seed skill's `tool_whitelist` must resolve to a
    /// real entry in the tool registry. This is the registry-backed replacement
    /// for the former per-skill drift detectors: a typo or a reference to a
    /// removed tool fails here instead of silently producing a whitelist entry
    /// that can never match a dispatchable tool.
    #[test]
    fn all_skill_whitelist_tools_are_registered() {
        use crate::local_agent::tools::Tool;
        for seed in seed_skill_nodes() {
            for tool_name in tmpl_tool_whitelist(&seed) {
                assert!(
                    Tool::from_name(&tool_name).is_some(),
                    "Skill '{}' whitelists unknown tool '{}' — it is not in the tool registry \
                     (Tool enum). Fix the name or add the tool to the registry.",
                    seed.title,
                    tool_name
                );
            }
        }
    }

    /// Blast radius is derived from each seeded skill's `tool_whitelist`
    /// (ADR-038), so the derivation must agree with what the seeds actually
    /// declare. This pins the classification against the real seed data rather
    /// than a stub, and fails if a seed's whitelist gains or loses a write tool
    /// without that being an intentional change to its Stage-2 bar.
    ///
    /// Both rungs are pinned, not just the mutating one. `Node Deletion` is
    /// currently the only *destructive* seed, and that is a property of the
    /// seed data rather than of the registry: `removes_user_data` pins that
    /// `delete_node` is the only destructive tool, but nothing there stops a
    /// second seed from whitelisting it. Without the third column, adding
    /// `delete_node` to (say) `Organization` would silently move that skill to
    /// the strictest bar in the system — and change which candidate may
    /// contribute destructive tools at all — while every assertion here still
    /// passed, because `should_mutate` was already `true` for it.
    #[test]
    fn seeded_skills_classify_by_blast_radius_as_expected() {
        let expected_blast_radius = [
            // (title, mutating, destructive)
            ("Node Creation", true, false),
            ("Schema Creation", true, false),
            ("Graph Editing", true, false),
            ("Relationship Management", true, false),
            ("Node Deletion", true, true),
            ("Conflict Journal", true, false),
            ("Node Merge", true, true),
            ("Bulk Import", true, false),
            ("Organization", true, false),
            ("Play Authoring", true, false),
            ("Research & Search", false, false),
        ];

        for (title, should_mutate, should_destroy) in expected_blast_radius {
            let seed = seed_skill_nodes()
                .into_iter()
                .find(|t| t.title == title)
                .unwrap_or_else(|| panic!("seed skill '{title}' must exist"));
            let tools = tmpl_tool_whitelist(&seed);
            // Exercise the production classifier rather than restating its
            // rule: a reimplementation here would keep passing while
            // `skill_is_mutating` regressed, which is the opposite of what
            // this test is for.
            let candidate = crate::agent_types::SkillCandidate {
                id: format!("seed-{title}"),
                name: title.to_string(),
                use_for: String::new(),
                score: 1.0,
                tools: tools.clone(),
                instructions: String::new(),
                schema_metadata: serde_json::json!([]),
                schemas_linked: false,
                role: Default::default(),
                pinned: false,
            };
            let mutates = crate::local_agent::routing::skill_is_mutating(&candidate);
            assert_eq!(
                mutates, should_mutate,
                "skill '{title}' blast radius changed; whitelist is {tools:?}"
            );
            let destroys = crate::local_agent::routing::skill_is_destructive(&candidate);
            assert_eq!(
                destroys, should_destroy,
                "skill '{title}' gained or lost the ability to irreversibly remove user data; \
                 whitelist is {tools:?}. This changes its Stage-2 score bar AND whether it may \
                 contribute destructive tools when it is not the retrieved winner."
            );
        }
    }

    /// A skill's description is EMBEDDED for retrieval, and embeddings have no
    /// notion of negation: a clause saying "not to record, update, or mark"
    /// lands NEARER those intents, not further from them. A description may
    /// therefore contain only words for what the skill DOES.
    ///
    /// Regression test for a measured defect, not a style rule. `Node Deletion`
    /// carried exactly that disclaimer and was retrieved into the Stage-2 top-3
    /// on all 18 turns of a 6-rep run — including every turn that then failed
    /// for want of `update_node`. The user prompt was "mark it that way"; the
    /// word "mark" was in the disclaimer.
    ///
    /// Scoping rules belong in the instruction subtree (read as text), never in
    /// the description (embedded).
    #[test]
    fn no_seeded_use_for_names_operations_it_excludes() {
        // A negation followed, within the same clause, by a verb belonging to a
        // different operation. Matching the PAIR rather than the negation alone
        // keeps this on the failure mode that was actually measured.
        let negations = [
            "not to ",
            "not for ",
            "never ",
            "rather than ",
            "instead of ",
            "do not ",
            "don't ",
        ];
        let rival_verbs = [
            "record", "update", "mark", "look up", "create", "delete", "remove", "search", "edit",
            "modify",
        ];

        for tmpl in seed_skill_nodes() {
            let desc = tmpl_skill(&tmpl).use_for.to_lowercase();

            for neg in negations {
                let Some(at) = desc.find(neg) else { continue };
                let tail = &desc[at..];
                let clause = tail.split(['.', ';']).next().unwrap_or(tail);
                for verb in rival_verbs {
                    assert!(
                        !clause.contains(verb),
                        "skill {:?}'s description contains a negated capability clause \
                         ({neg:?} … {verb:?}): {clause:?}\n\
                         An embedding cannot represent \"not\" — naming an operation here pulls \
                         this skill TOWARD requests for it. Put the scoping rule in the skill's \
                         guidance subtree instead.",
                        tmpl.title,
                    );
                }
            }
        }
    }

    /// The verbs a real deletion request uses must all be present, since
    /// `use_for` is the entire retrieval signal for this skill. Guards the
    /// opposite failure from
    /// `no_seeded_use_for_names_operations_it_excludes`: a `use_for`
    /// narrowed so far that a genuine "get rid of this" no longer matches it.
    #[test]
    fn node_deletion_use_for_carries_the_destructive_verbs() {
        let desc = seed_skill_nodes()
            .into_iter()
            .find(|t| t.title == "Node Deletion")
            .map(|t| tmpl_skill(&t).use_for)
            .expect("Node Deletion must be seeded")
            .to_lowercase();

        for verb in [
            "delete",
            "remove",
            "erase",
            "purge",
            "discard",
            "trash",
            "get rid of",
        ] {
            assert!(
                desc.contains(verb),
                "Node Deletion's description is missing {verb:?}, a verb a real deletion \
                 request may use. Description: {desc:?}"
            );
        }
    }

    /// The words a real linking request uses must all be present, since the
    /// description is the entire retrieval signal for this skill. Regression
    /// test for a measured defect: the prior wording never used the words a
    /// user actually says for linking two things ("point at", "depends on",
    /// "must respect"), so it lost Stage-2 retrieval outright against a real
    /// linking prompt despite `create_relationship` being exactly the tool
    /// that turn needed.
    ///
    /// The linking verbs are asserted too. A draft that carried them bare
    /// crowded Organization out of its own top-3; aimed at "one record to
    /// another" they do not (see
    /// `control_prompt_still_routes_organization_every_rep`), and without
    /// them the skill led none of the linking requests in the confusion
    /// matrix.
    #[test]
    fn relationship_management_use_for_carries_the_linking_verbs() {
        let desc = seed_skill_nodes()
            .into_iter()
            .find(|t| t.title == "Relationship Management")
            .map(|t| tmpl_skill(&t).use_for)
            .expect("Relationship Management must be seeded")
            .to_lowercase();

        for phrase in [
            "points at",
            "depends on",
            "must respect",
            "edge",
            "link",
            "connect",
            "attach",
        ] {
            assert!(
                desc.contains(phrase),
                "Relationship Management's description is missing {phrase:?}, wording a real \
                 linking request may use. Description: {desc:?}"
            );
        }
    }

    /// No write tool may be reachable from only one skill.
    ///
    /// With `RETRIEVAL_TOP_K = 3`, a single-sourced write tool makes its own
    /// availability a lottery: if its sole owner misses the window, the tool
    /// does not exist for that turn and no amount of model reasoning recovers
    /// it. Measured on the locked model, 6 reps of one seeded chain on a warm
    /// index: the write turn failed 3 times, each failure a turn where Graph
    /// Editing placed outside the top 3 and nothing else carried `update_node`.
    ///
    /// Read tools already satisfy this naturally (`get_node` is in seven
    /// skills, `search_nodes` and `search_semantic` in six). This pins the same
    /// property for writes so a future skill split cannot silently reintroduce
    /// the single point of failure.
    ///
    /// `delete_node` is the deliberate exception: `stage2_permitted_names`
    /// admits destructive tools ONLY from the retrieval winner, so a second
    /// owner would widen the surface without widening availability, and
    /// ADR-038 gates the irreversible error hardest.
    #[test]
    fn no_write_tool_is_reachable_from_only_one_skill() {
        use std::collections::HashMap;

        let mut owners: HashMap<String, Vec<String>> = HashMap::new();
        for tmpl in seed_skill_nodes() {
            for tool in tmpl_tool_whitelist(&tmpl) {
                owners.entry(tool).or_default().push(tmpl.title.clone());
            }
        }

        // Tools whose single owner is a deliberate, reasoned exception.
        //
        // `delete_node`: `stage2_permitted_names` admits destructive tools ONLY
        // from the retrieval winner, so a second owner would widen the surface
        // without widening availability. ADR-038 gates the irreversible error
        // hardest, and that outranks convenience here.
        //
        // `create_schema` / `update_schema`: defining or altering a TYPE is a
        // genuinely distinct intent from writing an instance of one, and the
        // guidance for it is long and specific (enum shapes, title templates,
        // relationship-vs-field). Duplicating that whitelist onto an
        // instance-writing skill would offer the type-editing tools on ordinary
        // record writes — the same over-broad-surface failure as a deletion
        // skill being retrieved for a creation request, in the other direction.
        // Schema Creation also retrieves reliably on "I want to track X"
        // phrasing, which is what actually precedes these calls.
        //
        // `create_nodes_from_markdown`: Bulk Import's whitelist is exactly this
        // one tool, and the intent ("import this document") is lexically
        // unmistakable rather than an inflection of another request.
        //
        // `merge_conflict`: the same reasoning as `delete_node` — it archives
        // a node and re-points its edges, an irreversible-feeling structural
        // change. `stage2_permitted_names`-style destructive gating wants this
        // reachable from exactly one retrieval winner (Node Merge), not
        // offered alongside Conflict Journal's lower-stakes
        // dismiss/adopt-existing actions.
        //
        // `update_play`: the same reasoning as `create_schema`. Changing an
        // automation's rules is its own intent with its own long guidance
        // (read first, ask, write the list whole, repair), and no other skill
        // is a plausible home for it. The chat a play's Edit opens pins Play
        // Authoring, so there the tool does not depend on retrieval at all.
        //
        // `add_comment`, `reply_to_comment`, `edit_comment`: a comment is
        // its own intent, named by its own word ("comment", "reply"), and
        // its rule (never write a comment into the node's content) belongs
        // with its own guidance. Offered from Graph Editing as well, these
        // would sit beside `update_node` with no rule there for choosing.
        //
        // `delete_comment`: the same reasoning as `delete_node`, whose skill
        // it shares.
        const SINGLE_OWNER_BY_DESIGN: &[&str] = &[
            "delete_node",
            "create_schema",
            "update_schema",
            "create_nodes_from_markdown",
            "merge_conflict",
            "update_play",
            "add_comment",
            "reply_to_comment",
            "edit_comment",
            "delete_comment",
        ];

        // Enumerated from the REGISTRY, not from `owners`. Iterating the map
        // only sees tools some whitelist already mentions, so a write tool
        // removed from every whitelist has zero entries, never appears, and the
        // check meant to catch exactly that passes green — the unreachable case
        // being strictly worse than the single-owner case this test is named
        // for.
        let mut offenders: Vec<String> = crate::local_agent::tools::Tool::ALL
            .iter()
            .filter(|tool| tool.is_write())
            .map(|tool| tool.name())
            .filter(|name| !SINGLE_OWNER_BY_DESIGN.contains(name))
            .filter_map(|name| {
                let skills = owners.get(name).map(Vec::as_slice).unwrap_or_default();
                (skills.len() < 2).then(|| {
                    if skills.is_empty() {
                        format!("{name} (reachable from NO skill)")
                    } else {
                        format!("{name} (only {skills:?})")
                    }
                })
            })
            .collect();
        offenders.sort();

        assert!(
            offenders.is_empty(),
            "these write tools are reachable from fewer than two skills: {}\n\
             With RETRIEVAL_TOP_K = 3 that makes availability a lottery — if the sole owner \
             misses the window the tool does not exist for that turn, whatever the model does. \
             A tool reachable from NO skill is unavailable on every turn. \
             Give each a second plausible owner, or add it to SINGLE_OWNER_BY_DESIGN with the \
             reason.",
            offenders.join(", ")
        );
    }

    /// Pairing a write tool onto a second skill only removes the single point
    /// of failure if the skill's GUIDANCE also says when to reach for it.
    /// Whitelisting alone hands the model two write verbs with no rule for
    /// choosing, and the wrong choice is not a no-op: `create_node` where
    /// `update_node` was meant silently duplicates the user's data, and
    /// `update_node` where `create_node` was meant needs an id that does not
    /// exist.
    ///
    /// Pinned as a property rather than fixed once, because the fix was applied
    /// asymmetrically the first time — Node Creation got a disambiguation
    /// clause, Graph Editing got the tool and no clause at all.
    #[test]
    fn a_skill_carrying_both_write_verbs_disambiguates_them_in_its_guidance() {
        for tmpl in seed_skill_nodes() {
            let tools = tmpl_tool_whitelist(&tmpl);
            let carries = |name: &str| tools.iter().any(|t| t == name);
            if !(carries("create_node") && carries("update_node")) {
                continue;
            }
            for tool in ["create_node", "update_node"] {
                assert!(
                    tmpl.markdown_content.contains(tool),
                    "skill {:?} whitelists both create_node and update_node but its guidance \
                     never names {tool}. A model handed two write verbs with no rule for \
                     choosing picks one by phrasing, and the wrong pick either duplicates the \
                     user's record or writes to an id that does not exist.",
                    tmpl.title,
                );
            }
        }
    }

    /// `update_task_status` is the dedicated verb for a task's status, and a
    /// skill offering it alongside `update_node` has to say so — otherwise the
    /// model reaches for `field_values` and the status silently does not move.
    #[test]
    fn a_skill_carrying_update_task_status_names_it_in_its_guidance() {
        for tmpl in seed_skill_nodes() {
            if !tmpl_tool_whitelist(&tmpl)
                .iter()
                .any(|t| t == "update_task_status")
            {
                continue;
            }
            assert!(
                tmpl.markdown_content.contains("update_task_status"),
                "skill {:?} whitelists update_task_status but never names it in its guidance; \
                 the model will set status through update_node's field_values instead, which \
                 does not move a task's status.",
                tmpl.title,
            );
        }
    }

    #[test]
    fn update_schema_is_reachable_via_search_skills() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        assert!(
            tmpl_tool_whitelist(schema_skill).contains(&"update_schema".to_string()),
            "update_schema must be in Schema Creation tool_whitelist so the model can reach it"
        );
    }

    /// Schema Creation stays non-destructive: deleting a type is a separate
    /// request for Node Deletion, so the skill's body must not tell the model
    /// to delete one itself, and its whitelist must not hold `delete_node`
    /// (which would move it onto the destructive retrieval bar).
    #[test]
    fn schema_creation_sends_schema_deletion_to_node_deletion() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        assert!(
            !tmpl_tool_whitelist(schema_skill).contains(&"delete_node".to_string()),
            "Schema Creation must stay non-destructive"
        );
        let body = skill_body("Schema Creation");
        let rule = body
            .split("DELETING A SCHEMA")
            .nth(1)
            .expect("the delete-a-schema rule is part of the body")
            .split("\n\n")
            .next()
            .unwrap();
        assert!(rule.contains("Node Deletion"), "{rule}");
        assert!(rule.contains("separate"), "{rule}");
        assert!(rule.contains("never call delete_node here"), "{rule}");
        assert!(
            !rule.contains("then delete the schema node"),
            "the rule must not tell the model to delete the schema itself: {rule}"
        );
    }

    /// `UNIQUE_FIELD_FLAGS` reaches the Schema Creation body through an
    /// include marker — a future edit to that file could silently drop the
    /// `unique-field-flags` include with no compiler
    /// error, since the value is still a valid `String` either way. The
    /// `SCHEMA_RULES` structural tests (`no_rule_text_is_empty` etc.) only
    /// check the constant in isolation, not that it actually reaches the
    /// seeded markdown a model sees — this pins the advisory-only claim
    /// specifically, since a model that thinks `unique` is an enforced
    /// constraint could tell a user it will block duplicates, which is false
    /// (see `NodeService::find_duplicate_for`).
    ///
    /// The worked example demonstrating a unique-flagged field lives on
    /// `create_schema`'s own tool description now, per ADR-064 rule 1 and
    /// Finding 2 (the example the model reads right before calling is the
    /// one it reproduces) — checked below by
    /// `create_schema_tool_description_keeps_dev_domain_worked_example`, not
    /// here.
    #[test]
    fn schema_creation_guidance_covers_unique_field_flags() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("uniqueCaseInsensitive"),
            "Schema Creation guidance must mention uniqueCaseInsensitive"
        );
        assert!(
            md.to_lowercase().contains("advisory only"),
            "Schema Creation guidance must state the unique flag is advisory only, \
             not an enforced constraint"
        );
    }

    /// `ADD_ENUM_VALUES` is interpolated through a format-string placeholder
    /// that a future edit can drop with no compiler error, exactly like the
    /// rules pinned above.
    ///
    /// The discrimination is what's load-bearing, not the mention: `add_fields`
    /// is the operation an agent already knows, and reaching for it here
    /// declares a redundant second field instead of extending the vocabulary
    /// the user asked about. So this pins that the guidance names
    /// `add_field_values`, names `add_fields` as the wrong choice, and states
    /// the `extensible`/`enum` gate — a model told only "there is an
    /// add_field_values" would still guess wrong about which fields accept it.
    #[test]
    fn schema_creation_guidance_covers_add_field_values() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("add_field_values"),
            "Schema Creation guidance must name the add_field_values operation"
        );
        assert!(
            md.contains("NOT add_fields"),
            "Schema Creation guidance must steer away from add_fields — it is the \
             operation an agent reaches for by default, and it silently declares a \
             new field instead of extending the existing one"
        );
        assert!(
            md.contains("extensible: true"),
            "Schema Creation guidance must state the extensible gate so the model \
             checks eligibility rather than discovering it through a rejection"
        );
    }

    /// `TITLE_TEMPLATE_PLACEHOLDERS` is interpolated through a format-string
    /// placeholder, exactly like the rules pinned above — a future edit can
    /// drop the `{title_template_placeholders}` slot with no compiler error.
    ///
    /// The premise is what's load-bearing here, not the mention: a real
    /// session misread the original wording ("identity comes from its fields
    /// rather than free-form content") as a structured-data-vs-prose
    /// contrast, so it set a `title_template` on a single-field identity
    /// (producing a redundant duplicate field) and hand-assembled a title for
    /// a genuinely composed identity instead of templating it. This pins
    /// that the guidance states `content` IS the name for entity types
    /// (the missing premise), that `title_template` is for assembling from
    /// two or more fields (not any field-derived identity), and that a
    /// single-field identity goes directly into `content` with no template
    /// and no duplicate field — the three-way discrimination a model needs
    /// to avoid both failure directions.
    #[test]
    fn schema_creation_guidance_covers_title_template_discrimination() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("content is a node's name for entity types"),
            "Schema Creation guidance must state the premise that content is the \
             node's name for entity types — without it, the field-vs-content \
             distinction reads as structured-data-vs-prose instead of \
             one-field-vs-several"
        );
        assert!(
            md.contains("ASSEMBLE a title from two or more fields"),
            "Schema Creation guidance must state that title_template exists to \
             assemble a title from 2+ fields, not merely that identity \
             'comes from fields'"
        );
        assert!(
            md.contains("do NOT set title_template") && md.contains("do NOT add a separate field"),
            "Schema Creation guidance must state that a single-field identity \
             goes directly into content, with no template and no duplicate field"
        );
        assert!(
            md.contains("markdown primitives"),
            "Schema Creation guidance must name markdown primitives as the case \
             where content IS prose, not a name — the exception that keeps the \
             premise from over-generalizing to every node type"
        );
    }

    /// `GROUPING_IS_COLLECTIONS` and `COLLECTION_AT_CREATE_TIME` are
    /// interpolated through format-string placeholders, which a future edit
    /// can drop without any compiler error — the value is a valid `String`
    /// either way, so an unwired rule becomes text the local agent never
    /// sees. Registration in `SCHEMA_RULES`/`INTERACTION_RULES` does not
    /// imply the rule reached the seeded markdown; these pin that it did.
    ///
    /// Both claims are load-bearing rather than decorative. An agent that
    /// still prices a collection as a lookup-create-link sequence picks a
    /// `tags` array over the built-in grouping mechanism, which is the exact
    /// failure the guidance exists to prevent.
    #[test]
    fn schema_creation_guidance_steers_grouping_to_collections() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("tags"),
            "Schema Creation guidance must name the tags-field false friend"
        );
        assert!(
            md.contains("--collection"),
            "Schema Creation guidance must show the one-call collection form,              not merely assert that collections are preferable"
        );
        assert!(
            md.contains("not more expensive to write than an array element"),
            "Schema Creation guidance must state the cost comparison — an agent              that thinks a collection costs more still reaches for an array"
        );
    }

    /// The Organization skill must teach collection assignment at create time
    /// rather than the lookup-then-link sequence, and must not tell the model
    /// to have the user pre-create a collection the path resolver creates.
    #[test]
    fn organization_guidance_leads_with_the_one_call_form() {
        let seeds = seed_skill_nodes();
        let org_skill = seeds
            .iter()
            .find(|s| s.title == "Organization")
            .expect("Organization skill must exist");
        let md = &org_skill.markdown_content;

        assert!(
            md.contains("create_node takes a collection path directly"),
            "Organization guidance must lead with collection-at-create-time"
        );
        assert!(
            !md.contains("ask the user to create it first"),
            "Organization guidance must not ask the user to pre-create a              collection that resolve_path creates automatically"
        );
    }

    /// A rule that tells the model to "call `foo_bar`" is only actionable if
    /// `foo_bar` is a tool the model actually has. This shipped wrong once:
    /// the `add_field_values` guidance told the model to check eligibility
    /// with `get_schema_definition`, which is the core/CLI-layer RPC name and
    /// not on the local agent's tool surface at all. Nothing caught it —
    /// every other guard checks that a rule *reaches* a prompt, not that what
    /// the rule says is true of the tools that prompt is paired with.
    ///
    /// Scoped to the explicit `call <name>` / `calling <name>` phrasing rather
    /// than every snake_case token, because the rules are dense with
    /// non-tool identifiers (`core_values`, `blocked_by`, `title_template`)
    /// that a blanket scan would flag. The narrow form is what a model reads
    /// as an instruction to emit a tool call, which is exactly the claim that
    /// has to be true.
    #[test]
    fn rules_only_tell_the_model_to_call_tools_that_exist() {
        let known: std::collections::HashSet<&str> = crate::local_agent::tools::Tool::ALL
            .iter()
            .map(|t| t.name())
            .collect();

        // Every rule text on both surfaces, not just the ones reaching the
        // prompt today — a rule moved into the prompt later carries its
        // tool names with it.
        let mut texts: Vec<(&str, &str)> = Vec::new();
        for r in crate::skill_rules::SCHEMA_RULES {
            texts.push((r.id, r.imperative));
        }
        for r in crate::skill_rules::INTERACTION_RULES {
            texts.push((r.id, r.imperative));
        }
        for r in crate::skill_rules::PROCEDURE_RULES {
            texts.push((r.id, r.imperative));
        }

        let mut bad: Vec<String> = Vec::new();
        for (id, text) in texts {
            let words: Vec<&str> = text.split_whitespace().collect();
            for pair in words.windows(2) {
                let verb = pair[0].trim_matches(|c: char| !c.is_alphanumeric());
                if !verb.eq_ignore_ascii_case("call") && !verb.eq_ignore_ascii_case("calling") {
                    continue;
                }
                // A verb that ends its sentence ("…before calling. field_values
                // is…") has no object in the next one.
                if pair[0].ends_with(['.', '!', '?']) {
                    continue;
                }
                // Tool names reach here bare, backticked, followed by an
                // argument list, or possessive ("get_node's"). Trim the
                // leading punctuation, then cut at the first character that
                // cannot appear in an identifier — which covers `(`, `'` and
                // anything else a future rewording introduces, rather than
                // enumerating separators one at a time.
                let candidate =
                    pair[1].trim_start_matches(|c: char| !c.is_alphanumeric() && c != '_');
                let candidate = candidate
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .map_or(candidate, |end| &candidate[..end]);
                // Only underscored identifiers are tool-name shaped; this is
                // what keeps ordinary prose ("call the", "call is") out.
                if !candidate.contains('_') {
                    continue;
                }
                if !known.contains(candidate) {
                    bad.push(format!("{id} says to call {candidate:?}"));
                }
            }
        }

        assert!(
            bad.is_empty(),
            "these rules instruct the model to call tools that do not exist on the local \
             agent's surface: {}. A model told to call a missing tool either wastes a turn \
             on a hard error or treats the instruction as an unsatisfiable precondition and \
             declines the operation outright. Use a real name from Tool::ALL, or reword so \
             the rule does not name a tool call.",
            bad.join("; ")
        );
    }

    /// The prompt guidance tells the model to reach for `add_field_values`,
    /// but a model only emits a parameter its tool schema declares — so the
    /// guidance is inert unless `update_schema`'s schema actually advertises
    /// it. That declaration was missing entirely until the guidance landed,
    /// which is the exact failure this pins: the Schema Creation body and
    /// the tool schema are edited in different files, and a rule pointing at
    /// an undeclared parameter reads as working guidance right up until the
    /// model can't act on it.
    ///
    /// The prompt-assembly golden also covers this, but only as a byproduct
    /// of snapshotting the whole tool surface — a regeneration accepts any
    /// diff put in front of it, so it records the change rather than
    /// defending the property.
    #[test]
    fn update_schema_tool_schema_declares_add_field_values() {
        let params = crate::local_agent::tools::Tool::UpdateSchema
            .definition()
            .parameters_schema;
        let add_field_values = params
            .get("properties")
            .and_then(|p| p.get("add_field_values"))
            .expect(
                "update_schema's tool schema must declare add_field_values — without it the \
                 model is never told the parameter exists, and the prompt guidance steering \
                 it there cannot be acted on",
            );

        let item_props = add_field_values
            .get("items")
            .and_then(|i| i.get("properties"))
            .expect("add_field_values items must declare properties");
        for key in ["field", "values"] {
            assert!(
                item_props.get(key).is_some(),
                "add_field_values items must declare {key:?} — it is required by \
                 FieldValueAddition, which also denies unknown fields"
            );
        }

        let desc = add_field_values
            .get("description")
            .and_then(|d| d.as_str())
            .expect("add_field_values must carry a description");
        assert!(
            desc.contains("NOT add_fields"),
            "add_field_values' description must distinguish it from add_fields — that \
             confusion is the whole reason the parameter needs guidance, got: {desc:?}"
        );
        assert!(
            desc.contains("extensible: true"),
            "add_field_values' description must state the extensible gate, got: {desc:?}"
        );
    }

    /// The worked example that replaced Schema Creation's inline "EXAMPLE —
    /// Customer schema" block now lives on `create_schema`'s tool
    /// description (ADR-064 rule 1 / Finding 2). Pins its presence and its
    /// dev-workflow domain, so a future edit can't silently drop it or drift
    /// back to a business-domain example.
    #[test]
    fn create_schema_tool_description_keeps_dev_domain_worked_example() {
        let desc = crate::local_agent::tools::Tool::CreateSchema
            .definition()
            .description;
        assert!(
            desc.contains("Example call:") && desc.contains("\"coreValues\""),
            "create_schema's description must keep a worked example with a coreValues enum, got: {desc:?}"
        );
        assert!(
            desc.contains("Ticket") && desc.contains("ready_for_dev"),
            "create_schema's worked example must be dev-workflow domain (Ticket/status enum), got: {desc:?}"
        );
        for business_word in ["Invoice", "Customer", "Product"] {
            assert!(
                !desc.contains(business_word),
                "create_schema's description regressed to a business-domain example: found {business_word:?}"
            );
        }
    }

    /// Schema Creation's description must lead with the natural phrasing users
    /// actually use for wanting a new kind of thing tracked, not only technical
    /// schema vocabulary.
    ///
    /// Agent-matrix scenario 3 traced "I want to keep a record of the equipment
    /// my team checks out..." to semantic retrieval never surfacing this skill
    /// in the top-3 candidates — the description was a keyword list ("new
    /// type", "create schema") that this kind of request doesn't lexically
    /// match, so `create_schema` was unreachable and the model fell back to a
    /// bare `create_node` or split the request across two schemas trying to
    /// recover. This test can't validate retrieval outcome (that needs the
    /// real embedding model — see `bun run eval:agent`), but it pins the
    /// wording itself against an accidental future trim or revert, which
    /// would silently regress scenario 3 with no other signal in `cargo test`
    /// or `bun run test:all`.
    #[test]
    fn schema_creation_use_for_covers_natural_tracking_phrasing() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let description = tmpl_skill(schema_skill).use_for;

        let natural_phrases = ["keep track of", "log", "maintain records for"];
        assert!(
            natural_phrases.iter().any(|p| description.contains(p)),
            "Schema Creation description must contain at least one natural-language \
             tracking phrase ({natural_phrases:?}) alongside the technical keyword list, \
             or semantic retrieval will miss requests phrased like \
             'I want to keep a record of X' (agent-matrix scenario 3). Got: {description:?}"
        );
    }

    // -- Tool node seeding tests --------------------------------

    #[test]
    fn seed_tool_nodes_covers_all_registered_tools() {
        use crate::local_agent::tools::Tool;
        let tool_seeds = seed_tool_nodes();
        assert_eq!(
            tool_seeds.len(),
            Tool::ALL.len(),
            "seed_tool_nodes() must produce one node per Tool::ALL entry"
        );
    }

    #[test]
    fn seed_tool_nodes_have_required_properties() {
        for seed in seed_tool_nodes() {
            assert_eq!(seed.root_node_type, "tool-native");

            // Flat, bare field names: the write path moves each into the
            // bucket of the schema that declares it, `tool` or `tool-native`.
            let ns = &seed.root_properties;

            let handler = ns.get("handler").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                !handler.is_empty(),
                "Tool '{}' must have a handler key",
                seed.title
            );

            assert!(
                ns.get("source").is_none(),
                "Tool '{}' must not carry a source: its type says where it comes from",
                seed.title
            );

            let enabled = ns.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            assert!(
                enabled,
                "Built-in tool '{}' must be enabled=true",
                seed.title
            );

            assert!(
                ns.get("parameter_schema")
                    .map(|v| v.is_object())
                    .unwrap_or(false),
                "Tool '{}' must have a parameter_schema object",
                seed.title
            );

            let desc = ns.get("description").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                !desc.is_empty(),
                "Tool '{}' must have a non-empty description",
                seed.title
            );
        }
    }

    /// Built-in tools no `nodespace` command does the work of, each with the
    /// reason. A tool a seeded skill names must have a command or be here.
    const NO_CLI_EQUIVALENT: &[crate::local_agent::tools::Tool] = &[
        // Hands a question back to the user. An agent outside the app asks
        // the user itself: there is nothing to run.
        crate::local_agent::tools::Tool::RouteClarify,
        // Does three writes in one call (the task, its assignee link and its
        // `blocks` edge). The CLI form of the procedure gives those commands
        // one by one, so there is no single command to name.
        crate::local_agent::tools::Tool::CreateQuestionTask,
        // Writes the task, its brief, its checklist and its project link in
        // one call. The CLI form of the procedure gives those commands one
        // by one, so there is no single command to name.
        crate::local_agent::tools::Tool::CreateTask,
    ];

    /// Organization's rules tell the model to call `update_node` (add an
    /// existing node to a collection) and `create_node` (create with a
    /// collection path). The turn refuses a call to a tool it did not offer,
    /// so both must be on its whitelist, and it must stay in the mutating
    /// score band rather than moving to the destructive one.
    #[test]
    fn organization_whitelist_holds_the_tools_its_rules_call() {
        let tools = tmpl_tool_whitelist(
            &seed_skill_nodes()
                .into_iter()
                .find(|s| s.title == "Organization")
                .expect("Organization is seeded"),
        );
        for needed in ["update_node", "create_node"] {
            assert!(
                tools.iter().any(|t| t == needed),
                "Organization's rules call `{needed}` but its whitelist {tools:?} omits it"
            );
        }
        assert!(
            !tools
                .iter()
                .any(|t| crate::local_agent::tools::removes_user_data_tool(t)),
            "Organization must not become destructive: {tools:?}"
        );
    }

    /// Every built-in tool a seeded skill names, in its tool list or in its
    /// body, carries the CLI command an agent outside the app runs in its
    /// place. A fetch returns a skill's tools with their commands, and a tool
    /// with none is left out without a word, so a skill naming one would
    /// reach that agent with a step it cannot carry out.
    #[test]
    fn every_tool_a_seeded_skill_names_has_a_cli_command() {
        use crate::local_agent::tools::Tool;
        use nodespace_core::ops::skill_ops::names_identifier;

        for seed in SKILL_SEEDS {
            let body = seed.template().markdown_content;
            for tool in Tool::ALL {
                let named =
                    seed.tools.contains(&tool.name()) || names_identifier(&body, tool.name());
                if !named || NO_CLI_EQUIVALENT.contains(tool) {
                    continue;
                }
                assert!(
                    tool.cli_command().is_some(),
                    "{:?} names `{}`, which has no CLI command: give it one in \
                     `Tool::cli_command`, or record why it has none in NO_CLI_EQUIVALENT",
                    seed.title,
                    tool.name()
                );
            }
        }
        for tool in NO_CLI_EQUIVALENT {
            assert_eq!(
                tool.cli_command(),
                None,
                "`{}` has a command, so it does not belong in NO_CLI_EQUIVALENT",
                tool.name()
            );
        }
    }

    /// A seeded tool's node records the tool's command, and a tool with none
    /// leaves the field unset. Each command is a `nodespace` command and
    /// subcommand with no arguments.
    #[test]
    fn seed_tool_nodes_record_each_tools_cli_command() {
        use crate::local_agent::tools::Tool;
        for seed in seed_tool_nodes() {
            let tool = Tool::from_name(&seed.title).expect("a seeded tool is in the registry");
            let stored = seed
                .root_properties
                .get("cli_command")
                .and_then(|v| v.as_str());
            assert_eq!(stored, tool.cli_command(), "{}", seed.title);
            if let Some(command) = stored {
                let words: Vec<&str> = command.split(' ').collect();
                assert_eq!(words[0], "nodespace", "{command}");
                assert!((2..=3).contains(&words.len()), "{command}");
                assert!(
                    words.iter().all(|w| !w.is_empty() && !w.starts_with('-')),
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn seed_tool_nodes_handler_keys_match_registry() {
        use crate::local_agent::tools::Tool;
        for seed in seed_tool_nodes() {
            let handler = seed
                .root_properties
                .get("handler")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            assert!(
                Tool::from_name(handler).is_some(),
                "Tool node '{}' has handler '{}' not in registry",
                seed.title,
                handler
            );
        }
    }

    #[test]
    fn seed_tool_nodes_produce_valid_prepared_nodes() {
        for seed in seed_tool_nodes() {
            let nodes = prepare_nodes_from_template(&seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            assert!(!nodes.is_empty(), "Tool '{}' produced no nodes", seed.title);
            let root = &nodes[0];
            assert_eq!(root.node_type, "tool-native");
        }
    }
}

#[cfg(test)]
mod full_seed_db_tests {
    use super::*;
    use crate::local_agent::tools::Tool;
    use crate::prompt_assembler::PromptAssembler;
    use nodespace_core::db::SqliteStore;
    use nodespace_core::markdown::prepare_nodes_from_template;
    use nodespace_core::services::NodeService;
    use std::sync::Arc;

    /// End-to-end regression for the missing-tools half of the seed bug.
    ///
    /// `seed_nodes_from_templates` inserts every template group with a single
    /// `?` error path: if any node fails validation, the whole remaining batch
    /// is aborted. Previously the `create_schema` tool node (the 6th tool) was
    /// rejected by the external-tool `parameter_schema` depth guard, which
    /// silently dropped it AND every tool seeded after it (update_schema,
    /// update_task_status, create_relationship, get_related_nodes,
    /// search_skills, delete_node, create_nodes_from_markdown). The model was
    /// then offered only the first 5 tools — no create_schema, no search_skills.
    ///
    /// This seeds exactly the way the daemon does (prompts + skills + tools in
    /// one batch) and asserts every registered tool lands in the DB.
    #[tokio::test]
    async fn full_daemon_seed_inserts_all_tool_nodes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("t.db");
        let mut store = Arc::new(SqliteStore::new(db).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());

        let prompts = PromptAssembler::seed_agent_guidance_nodes();
        let skills = seed_skill_nodes();
        let tools = seed_tool_nodes();
        let mut groups = Vec::new();
        for t in prompts.iter().chain(skills.iter()).chain(tools.iter()) {
            groups.push(prepare_nodes_from_template(t).expect("template expands"));
        }
        ns.seed_nodes_from_templates(groups)
            .await
            .expect("full daemon seed must succeed (no tool dropped by validation)");

        let q = nodespace_core::ops::node_ops::query_nodes(
            &ns,
            nodespace_core::ops::node_ops::QueryNodesInput {
                node_type: Some("tool".to_string()),
                limit: Some(256),
                offset: None,
                collection_id: None,
                collection: None,
                filters: None,
            },
        )
        .await
        .unwrap();
        let names: Vec<String> = q
            .nodes
            .iter()
            .filter_map(|n| n.get("content").and_then(|v| v.as_str()).map(String::from))
            .collect();

        assert_eq!(
            names.len(),
            Tool::ALL.len(),
            "all {} tool nodes should be seeded, got {:?}",
            Tool::ALL.len(),
            names
        );
        // The two tools the seed bug previously dropped must be present.
        assert!(
            names.iter().any(|n| n == "create_schema"),
            "create_schema must seed"
        );
        assert!(
            names.iter().any(|n| n == "search_skills"),
            "search_skills must seed"
        );
    }
}
