//! The skill confusion matrix: for every seeded skill, the requests it should
//! win, ranked against the real registry with the locked embedding model.
//!
//! A skill's `use_for` and `not_for` are retrieval text, and wording that
//! reads as equivalent ranks very differently. This is the record those texts
//! are written against: each request names the skill that owns it, and a run
//! shows where that skill ranks, by how much, and which neighbour is closest.
//!
//! A request is won or lost on the candidates routing judges
//! (`routing::retrieve_candidates`, then `routing::select_candidates`), which
//! is what a turn runs on: routing reads a request's shape as well as ranking
//! it, so a request retrieval alone loses can be one the product serves. The
//! scores recorded beside each verdict are retrieval's own, across the whole
//! registry, so a row shows what the texts did before any shape was read.
//! `REQUESTS_ANOTHER_SKILL_MUST_NOT_LEAD` holds the confusions: requests that
//! share a skill's vocabulary and belong to a different one.
//! `REQUESTS_NO_ISSUE_SKILL_REACHES` holds the plain to-dos, for which no
//! issue skill may even be judged: those skills are procedures, which never
//! lead.
//!
//! Two files are kept beside the prompt goldens, in
//! `tests/golden/skill_retrieval/`:
//!
//!   - `baseline.tsv`: the scores before the texts were audited. Frozen; it
//!     is the "before" column.
//!   - `current.tsv`: the scores of the seeded texts as they are. Rewrite it
//!     with `UPDATE_GOLDEN=1` after changing any `use_for` or `not_for`, and
//!     read the diff. `current.sha256` is a digest of the text it was recorded
//!     from, which a test in the gate holds the skill files to.
//!
//! `current.tsv` is recorded on the default embedding configuration, which is
//! Metal on a Mac, and never with `NODESPACE_FORCE_CPU` or
//! `NODESPACE_LIVE_EMBED_MODEL` set: the CPU backend moves every score by a
//! few thousandths, so a diff between recordings on two backends reads as a
//! change of wording where there was none, and flips any lead that small.
//! `UPDATE_GOLDEN=1` refuses to write it on any other configuration.
//!
//! Ranks are asserted; scores are recorded only, since they are compared
//! against each other and never against a fixed number.
//!
//! Ignored by default, like the rest of the live suite: it loads the real
//! embedding model. Run explicitly:
//!
//! ```text
//! cargo nextest run -p nodespace-agent --test it skill_confusion_matrix:: --run-ignored only --no-capture -j 1
//! ```

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use nodespace_agent::agent_types::SkillCandidate;
use nodespace_agent::local_agent::routing::{
    leading_tool_bearing_candidate, lookup_retrieval_query, skill_can_create_a_record,
    RETRIEVAL_TOP_K,
};
use nodespace_agent::skill_pipeline::seed_skill_nodes;
use nodespace_core::models::{SkillFields, SkillRole};
use nodespace_core::ops::skill_ops::{find_skills, FindSkillsInput};
use nodespace_core::services::{NodeEmbeddingService, NodeService};
use sha2::{Digest, Sha256};

use crate::live_embedding_prefix_measurement::SKILL_CASES;
use crate::live_skill_retrieval_stability::{
    routed_candidates, seed_and_embed_registry, REPS, TEXT_OVERRIDES_VAR,
};

/// Where the request's owner must rank, on every rep. A procedure skill is
/// ranked in its own lane (ADR-038): `find_skills` returns the best one after
/// the tool skills, so its owner holds the request by being that one, and
/// `First` and `Window` mean the same for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    /// Leads the candidates Stage 2 judges: the skill's declared write-tool
    /// fields and any destructive tool are offered only from the leading
    /// candidate.
    First,
    /// Among the candidates Stage 2 judges. For a request two skills can both
    /// serve, where either leading is correct.
    Window,
    /// The leading candidate can create a record. For one new record of a
    /// type that exists: two skills hold `create_node`, routing reads the
    /// adding verb to keep one of them among the candidates
    /// (`routing::retrieve_candidates`), and the turn is served by whichever
    /// leads. The owner is still the skill the scores are recorded for.
    LeadCreates,
}

/// One request and the skill that owns it.
struct Case {
    request: &'static str,
    owner: &'static str,
    want: Want,
    /// The request is the topic of a lookup, which retrieval never sees bare:
    /// the router embeds [`lookup_retrieval_query`] of it.
    lookup: bool,
}

impl Case {
    /// What retrieval embeds for this request.
    fn query(&self) -> String {
        if self.lookup {
            lookup_retrieval_query(self.request)
        } else {
            self.request.to_string()
        }
    }
}

const fn first(request: &'static str, owner: &'static str) -> Case {
    Case {
        request,
        owner,
        want: Want::First,
        lookup: false,
    }
}

const fn window(request: &'static str, owner: &'static str) -> Case {
    Case {
        request,
        owner,
        want: Want::Window,
        lookup: false,
    }
}

/// One new record of a type that exists, which a skill that can create must
/// lead.
const fn add(request: &'static str) -> Case {
    Case {
        request,
        owner: "Node Creation",
        want: Want::LeadCreates,
        lookup: false,
    }
}

/// A lookup of `topic`, which Research & Search must lead.
const fn lookup(topic: &'static str) -> Case {
    Case {
        request: topic,
        owner: "Research & Search",
        want: Want::First,
        lookup: true,
    }
}

/// Requests for the built-in skills, beyond the labelled set the embedding
/// prefix study already holds ([`SKILL_CASES`]). Weighted toward the skills
/// that set leaves thin, and toward wording a neighbour shares.
const CASES: &[Case] = &[
    // Research & Search, including lookups that name a state another skill
    // changes, or a subject another skill is about.
    lookup("the notes from last week's planning call"),
    lookup("unpaid invoices"),
    lookup("tasks that are done"),
    lookup("resolved incidents"),
    lookup("how offline sync works"),
    lookup("why we chose Postgres"),
    lookup("what is due this week"),
    lookup("duplicate customer records"),
    lookup("tasks that depend on the API migration"),
    lookup("notes in the Cooking collection"),
    // Node Creation: one record of a type that already exists.
    // The two Node Creation itself leads keep the stricter verdict.
    first("create a ticket for the login bug", "Node Creation"),
    first("add a new customer called Harbor Freight", "Node Creation"),
    add("new note: call the plumber"),
    add("make a task to renew the domain"),
    add("log today's gig at the Blue Room, paid 300"),
    add("add another album: Blue Train by Coltrane"),
    // Schema Creation: a kind of thing, or a change to one.
    first("add a severity field to tickets", "Schema Creation"),
    first(
        "rename the owner field on projects to lead",
        "Schema Creation",
    ),
    first(
        "I want to keep a record of the books I lend out",
        "Schema Creation",
    ),
    first(
        "define a new type for vendors with a name and a contact",
        "Schema Creation",
    ),
    first(
        "tickets should also have an environment, staging or production",
        "Schema Creation",
    ),
    // A new kind named after another skill's subject, as Stage 1 words it.
    // Retrieval alone leads each with that skill; routing reads the shape
    // (`routing::is_new_kind_shaped`).
    first(
        "set up Postmortems with a severity and review date",
        "Schema Creation",
    ),
    first(
        "keep track of merge requests with a reviewer and a status",
        "Schema Creation",
    ),
    first(
        "set up Deletion requests with a requester and a due date",
        "Schema Creation",
    ),
    // Graph Editing: an existing record changes and stays.
    first("rename the Q3 plan to Q3 roadmap", "Graph Editing"),
    first(
        "set the due date on the roofing task to Friday",
        "Graph Editing",
    ),
    first(
        "bump the priority on the login bug to high",
        "Graph Editing",
    ),
    first("the Camden invoice came in, mark it paid", "Graph Editing"),
    first(
        "change the amount on the Acme invoice to 2600",
        "Graph Editing",
    ),
    // Relationship Management: an edge between two records.
    // An edge to a decision is Recording a Decision's link step as much as
    // it is an edge: either may lead.
    window(
        "record an edge between the rebuild task and the storage decision",
        "Relationship Management",
    ),
    first(
        "connect the retro notes to the sprint they belong to",
        "Relationship Management",
    ),
    first(
        "this task depends on the API migration",
        "Relationship Management",
    ),
    first(
        "the launch task is blocked by the security review",
        "Relationship Management",
    ),
    first(
        "attach the contract to the Harbor Freight account",
        "Relationship Management",
    ),
    window(
        "which tasks depend on the API migration?",
        "Relationship Management",
    ),
    // Organization: membership of a collection.
    first("group these notes under Travel", "Organization"),
    first(
        "move the recipe notes into the Cooking collection",
        "Organization",
    ),
    first(
        "categorize these receipts as business expenses",
        "Organization",
    ),
    first(
        "add the roofing quote to the House collection",
        "Organization",
    ),
    // Node Deletion.
    first("delete the note about the plumber", "Node Deletion"),
    first("trash the old meeting notes", "Node Deletion"),
    first("erase that draft", "Node Deletion"),
    first("drop the cancelled gigs", "Node Deletion"),
    first(
        "delete the comment I left on the venue list",
        "Node Deletion",
    ),
    // Commenting on a Node: read, add, reply to or change a comment.
    //
    // A window case, not a first: the adding verb keeps Node Creation, the
    // skill that can create a record, ahead of this skill (0.780 to 0.775),
    // and every wording measured that put this skill first also took "Add a
    // new task to follow up with the vendor next week" and "add a task to
    // call the roofer on Friday" from Node Creation. Second is enough for
    // `add_comment` to be offered, and the tasks eval's `comment-add`
    // scenario checks that the agent then comments rather than creating a
    // node.
    window(
        "add a comment to the caching spec saying the TTL looks too long",
        "Commenting on a Node",
    ),
    // Answering what someone asked in a comment is a reply to it, though the
    // request never says "reply".
    first(
        "answer the question Priya asked in the comments on the pricing page",
        "Commenting on a Node",
    ),
    // What the question is about, or the answer the user dictated, after the
    // record. Ranked on its words this skill is 9th (0.720), with Answering a
    // Question first. Routing reads the reply shape and adds the best skill
    // that can reply (`routing::retrieve_candidates`).
    first(
        "answer the question in comments on the hiring plan about whether the two backend \
         roles will open in March if the budget is approved",
        "Commenting on a Node",
    ),
    first(
        "reply to Dana's comment on the rollout plan",
        "Commenting on a Node",
    ),
    first(
        "what did people say in the comments on the sync decision?",
        "Commenting on a Node",
    ),
    first(
        "comment on the word 'quarterly' in the planning doc to ask which quarter",
        "Commenting on a Node",
    ),
    // Conflict Journal: inspect or dismiss a recorded collision.
    first("list the sync collisions", "Conflict Journal"),
    first("which records are colliding?", "Conflict Journal"),
    // Node Merge: two records become one.
    first("merge the two Sarah Chen records", "Node Merge"),
    first(
        "combine these duplicate customer records into one",
        "Node Merge",
    ),
    first(
        "these two contacts are the same person, merge them",
        "Node Merge",
    ),
    first(
        "fold the duplicate Acme account into the original",
        "Node Merge",
    ),
    first(
        "dedupe the two vendor entries for Harbor Freight",
        "Node Merge",
    ),
    // Play Workflow State: why an automation did nothing.
    first(
        "why didn't the play trigger for this task?",
        "Play Workflow State",
    ),
    first(
        "why hasn't the automation fired on the invoice?",
        "Play Workflow State",
    ),
    first(
        "what's still missing before the rule runs for this ticket?",
        "Play Workflow State",
    ),
    // Play Authoring: change an automation.
    first("turn off the rollover play", "Play Authoring"),
    first(
        "change the play so it runs when a task is marked done",
        "Play Authoring",
    ),
    first(
        "add a rule that archives invoices once they're paid",
        "Play Authoring",
    ),
    first("make the automation skip cancelled tasks", "Play Authoring"),
    // Bulk Import: a document becomes many nodes.
    first("import my notes folder", "Bulk Import"),
    first("bring in this markdown file as a document", "Bulk Import"),
    first("create nodes from this markdown outline", "Bulk Import"),
    first("import the README into the knowledge base", "Bulk Import"),
    first("put this document into NodeSpace", "Bulk Import"),
    first("copy this Google Doc here", "Bulk Import"),
    // Writing a Spec: what is being built and how done is judged.
    first("write a spec for the CSV export feature", "Writing a Spec"),
    first(
        "spec out offline sync with its acceptance criteria",
        "Writing a Spec",
    ),
    first(
        "draft the requirements for the billing rework",
        "Writing a Spec",
    ),
    window("approve the offline sync spec", "Writing a Spec"),
    // A new feature or a new app, said without the word "spec": work large
    // enough to agree before it is built.
    window("I want to add a new feature", "Writing a Spec"),
    window("I want to build a new app", "Writing a Spec"),
    // Splitting a Spec into Issues.
    first(
        "break the export spec down into issues",
        "Splitting a Spec into Issues",
    ),
    first(
        "split this spec into work items with checklists",
        "Splitting a Spec into Issues",
    ),
    first(
        "turn the approved spec into issues",
        "Splitting a Spec into Issues",
    ),
    // Asking the User: an unclear request, worked through one decision at a
    // time.
    window("this is unclear", "Asking the User"),
    window("I'm not sure what I want", "Asking the User"),
    window("help me think this through", "Asking the User"),
    // Explaining: a request to be told again, which a question does not answer.
    window("I don't understand", "Explaining"),
    window("I don't follow what you mean", "Explaining"),
    // Implementing an Issue: the work itself, from the queue to review.
    first("pick up the next ready task", "Implementing an Issue"),
    first(
        "start working on the next task in the queue",
        "Implementing an Issue",
    ),
    first("implement the export task", "Implementing an Issue"),
    first("continue the issue I was working on", "Implementing an Issue"),
    // Reviewing an Issue: the review queue.
    first(
        "review the task that is awaiting review",
        "Reviewing an Issue",
    ),
    first("work the review queue", "Reviewing an Issue"),
    first(
        "check the finished work on the export task",
        "Reviewing an Issue",
    ),
    // Addressing Review Findings has no requests here: a procedure ranks in
    // a lane that surfaces one skill, and its sibling Reviewing an Issue owns
    // the review vocabulary. It reaches an agent through the Changes
    // requested queue it is attached to, and is not found by request.
    // Completing an Issue: closing one, and a close that was refused.
    first("close out the export issue", "Completing an Issue"),
    first("it won't let me mark this issue done", "Completing an Issue"),
    window("mark the export issue done", "Completing an Issue"),
    // Recording a Decision.
    first(
        "record the decision to use Postgres for sessions",
        "Recording a Decision",
    ),
    first(
        "log an architecture decision: we are going with gRPC",
        "Recording a Decision",
    ),
    first(
        "supersede the old caching decision with this one",
        "Recording a Decision",
    ),
    // Diagnosing a Bug: a defect whose cause is not known.
    first(
        "the export crashes on large files and I don't know why",
        "Diagnosing a Bug",
    ),
    first(
        "find out why the sync keeps dropping edits",
        "Diagnosing a Bug",
    ),
    first(
        "track down the cause of this regression in the importer",
        "Diagnosing a Bug",
    ),
    // Prototyping: a design question that running code answers.
    first(
        "prototype both caching approaches and see which is faster",
        "Prototyping",
    ),
    first(
        "build a quick throwaway to check the batched write is feasible",
        "Prototyping",
    ),
    first(
        "try out a spike to see whether the new index fits the data",
        "Prototyping",
    ),
    // Researching: a fact found in primary sources and cited.
    first(
        "research how the sqlite-vec library handles concurrent writes and cite its documentation",
        "Researching",
    ),
    first(
        "investigate what the licence of this library allows and cite it",
        "Researching",
    ),
    first(
        "research what the OAuth standard requires for token expiry and cite the source",
        "Researching",
    ),
    // Deprecating and Migrating: retiring something others may rely on.
    first(
        "deprecate the v1 export API and move callers to v2",
        "Deprecating and Migrating",
    ),
    first(
        "phase out the old settings format without breaking anyone",
        "Deprecating and Migrating",
    ),
    first(
        "plan the removal of the legacy importer",
        "Deprecating and Migrating",
    ),
    // Shipping a Change: a reviewed change released in stages.
    first(
        "roll out the export change to users in stages with a rollback",
        "Shipping a Change",
    ),
    first(
        "get the approved change released and record what we observe after",
        "Shipping a Change",
    ),
    first(
        "write the pre-release checklist for the billing change",
        "Shipping a Change",
    ),
    // Instrumenting a Change: what to log and measure.
    first(
        "decide what the export change should log and measure",
        "Instrumenting a Change",
    ),
    first(
        "add metrics and tracing criteria to the sync task",
        "Instrumenting a Change",
    ),
    first(
        "what error rate and latency should we monitor for this change",
        "Instrumenting a Change",
    ),
    // Setting Up Agents and Repositories: agents, a desktop app, the default database and
    // a checkout's project.
    first("set NodeSpace up for my agents", "Setting Up Agents and Repositories"),
    first(
        "link this repository to its software project",
        "Setting Up Agents and Repositories",
    ),
    first(
        "which of my coding agents have the NodeSpace skill",
        "Setting Up Agents and Repositories",
    ),
    first(
        "connect Claude Desktop to NodeSpace",
        "Setting Up Agents and Repositories",
    ),
    // Setting Up Project Standards: draft, attach, or update standards of a
    // software project.
    first(
        "set up standards for my software project",
        "Setting Up Project Standards",
    ),
    first(
        "draft project standards from our repository guide",
        "Setting Up Project Standards",
    ),
    first(
        "change the standards attached to this software project",
        "Setting Up Project Standards",
    ),
    first(
        "update the standards for my software project",
        "Setting Up Project Standards",
    ),
    first(
        "attach our shared engineering standards to this project",
        "Setting Up Project Standards",
    ),
    // Authoring a Skill: an instruction written down for later.
    first("write a skill for how we cut releases", "Authoring a Skill"),
    first(
        "save this procedure so the agent follows it next time",
        "Authoring a Skill",
    ),
    first(
        "teach the agent our naming conventions",
        "Authoring a Skill",
    ),
    first(
        "update the release skill to mention the changelog",
        "Authoring a Skill",
    ),
    first(
        "undo my changes to the built-in research skill",
        "Authoring a Skill",
    ),
    // Creating an Issue: work found outside a spec, and the questions waiting
    // on the user.
    window(
        "file a bug: the export button does nothing",
        "Creating an Issue",
    ),
    window(
        "record a chore to upgrade the build tooling",
        "Creating an Issue",
    ),
    // A question that work waits on, put to the person who owes the answer.
    window(
        "ask Priya to confirm the API rate limit before I finish the SDK docs",
        "Answering a Question",
    ),
    window(
        "put a question to Marcus about which database region we picked, the deploy checklist waits on his answer",
        "Answering a Question",
    ),
    // The same, as Stage 1 words it when the request names a work item and
    // the subject of the question: the subject's nouns ("migration guide",
    // "v1 export format") are what the query shares with other skills.
    window(
        "put down a question for Anoop about whether the migration guide covers v1 export format or only v2",
        "Answering a Question",
    ),
    window(
        "ask Anoop about migration guide coverage for v1 export format or just v2 and wait until he replies before writing the migration guide",
        "Answering a Question",
    ),
    window(
        "create a question for Anoop to decide between v1 exports and v2 only before Write the migration guide can move",
        "Answering a Question",
    ),
    // Work put down for a person, as Stage 1 words it: an issue for them.
    window(
        "create an issue for Anoop regarding v1 export format or only v2 coverage of the migration guide",
        "Creating an Issue",
    ),
    window(
        "create an issue for Priya to confirm the API rate limit before finishing SDK docs",
        "Creating an Issue",
    ),
    window(
        "create an issue for Marcus about which database region we picked that is blocking the deploy checklist",
        "Creating an Issue",
    ),
    window(
        "create an issue for Dana: whether legal approved the launch copy and I am blocked on the press release until she replies",
        "Creating an Issue",
    ),
    // Work to be tracked, or found out and written up as work, as Stage 1
    // words it. The first two are what Stage 1 made of two requests an agent
    // evaluation sends. Addressing Review Findings led the second by a hair
    // until its `not_for` named finding out why and writing it up as a task,
    // and Instrumenting a Change led the first by a hair (0.928 against
    // 0.926) until its `not_for` named getting a bug tracked as work.
    first(
        "mark the checklist item for Query engine rewrite release branch as work to be tracked",
        "Creating an Issue",
    ),
    first(
        "find out why a checklist box on the release branch is unticked after being marked done and write up what was found as an issue in Query engine rewrite",
        "Creating an Issue",
    ),
    first(
        "raise the unticked checklist box on the release branch as an issue in Query engine rewrite",
        "Creating an Issue",
    ),
    // The same request in the words a user who says "task" uses. It missed
    // when the recording moved from CPU to Metal: Creating a Task led
    // Implementing a Task by 0.002, less than the backend moves a score.
    first(
        "raise the unticked checklist box on the release branch as a task in Query engine rewrite",
        "Creating an Issue",
    ),
    first(
        "investigate why a task can be done with an unticked checklist box and record the cause and a regression check as an issue under Query engine rewrite",
        "Creating an Issue",
    ),
    // New work a decision may already decline: Stage 1 writes these queries
    // for "Add a task to build a GraphQL API.", "Make a ticket to implement a
    // GraphQL API." and "We should build a GraphQL API. Put it on the
    // backlog."; the procedure that checks for a declining decision must be
    // among the candidates, or the turn creates the task at once.
    window(
        "create a task to build a GraphQL API",
        "Creating an Issue",
    ),
    window(
        "make a ticket to implement a GraphQL API",
        "Creating an Issue",
    ),
    window(
        "put building a GraphQL API on the backlog",
        "Creating an Issue",
    ),
    // Editing an Issue: an issue that is already filed, changed in place.
    window(
        "change the priority of the export issue to high",
        "Editing an Issue",
    ),
    window("cancel the issue for the login bug", "Editing an Issue"),
    window(
        "retitle the CSV export issue",
        "Editing an Issue",
    ),
    window("assign the export issue to Priya", "Editing an Issue"),
    window("what is waiting on me?", "Answering a Question"),
    window(
        "show me the questions I still have to answer",
        "Answering a Question",
    ),
    // Stage 1 clarifies this one, and the message itself is then the query.
    window(
        "What's waiting on me? Go ahead and resolve the open question.",
        "Answering a Question",
    ),
];

/// The confusions: a request that shares `skill`'s vocabulary and belongs to
/// another, so `skill` must not lead it. Where the owner is one skill, the
/// request is also a [`Case`] above; these add the requests any of several
/// skills may serve, where only the wrong one is pinned.
const REQUESTS_ANOTHER_SKILL_MUST_NOT_LEAD: &[(&str, &str)] = &[
    // A record of a type that already exists is not a new kind of thing.
    ("create a ticket for the login bug", "Schema Creation"),
    (
        "add a new customer called Harbor Freight",
        "Schema Creation",
    ),
    (
        "add another album: Blue Train by Coltrane",
        "Schema Creation",
    ),
    (
        "log today's gig at the Blue Room, paid 300",
        "Schema Creation",
    ),
    // A saved query or view reads records; it defines no type.
    ("save a view of my overdue invoices", "Schema Creation"),
    ("create a saved query for open tickets", "Schema Creation"),
    ("make a filter for tasks due this week", "Schema Creation"),
    ("set up a board of tickets by status", "Schema Creation"),
    // A comment is said about a record; it does not change the record.
    (
        "add a comment to the caching spec saying the TTL looks too long",
        "Graph Editing",
    ),
    // A question waiting on the user is theirs to answer, not a comment to
    // reply to: the query Stage 1 writes for "pick up the question that's
    // pending my reply" says "reply", and with this skill leading the agent
    // recorded an answer instead of asking.
    (
        "deal with pending question for me to reply to",
        "Commenting on a Node",
    ),
    // A new kind of thing is not one record.
    ("I need a tracker for the venues I book", "Node Creation"),
    ("start keeping tabs on who owes me money", "Node Creation"),
    // Pointing one record at another is an edge, not a field.
    ("link this invoice to the Acme account", "Graph Editing"),
    (
        "attach the contract to the Harbor Freight account",
        "Graph Editing",
    ),
    // Membership of a collection is not an edge between two records.
    (
        "Add this note to my reading list collection",
        "Relationship Management",
    ),
    (
        "move the recipe notes into the Cooking collection",
        "Relationship Management",
    ),
    // Combining duplicates is a merge; the journal only lists and dismisses.
    ("merge the two Sarah Chen records", "Conflict Journal"),
    (
        "combine these duplicate customer records into one",
        "Conflict Journal",
    ),
    ("show me the open conflicts", "Node Merge"),
    // Not following something is a request to be told again, not a decision
    // to work through.
    ("I don't understand", "Asking the User"),
    ("I don't follow what you mean", "Asking the User"),
    // One record is not a document to import.
    ("add a task to call the roofer on Friday", "Bulk Import"),
    ("new note: call the plumber", "Bulk Import"),
    // One new task is a record, not a spec's breakdown and not work to do.
    (
        "make a task to renew the domain",
        "Splitting a Spec into Issues",
    ),
    ("make a task to renew the domain", "Implementing an Issue"),
    // An automation is a play, not a written instruction.
    (
        "add a rule that archives invoices once they're paid",
        "Authoring a Skill",
    ),
    ("turn off the rollover play", "Authoring a Skill"),
    // A new kind of record is a type, not one decision or one spec.
    (
        "define a new type for vendors with a name and a contact",
        "Writing a Spec",
    ),
    (
        "I want to keep a record of the books I lend out",
        "Recording a Decision",
    ),
];

/// The skills that work on an issue, one change that one pull request
/// delivers: every seeded skill offered for issues, and Editing an Issue.
/// None of them serves a plain to-do.
const ISSUE_SKILLS: &[&str] = &[
    "Creating an Issue",
    "Editing an Issue",
    "Implementing an Issue",
    "Reviewing an Issue",
    "Addressing Review Findings",
    "Completing an Issue",
    "Shipping a Change",
    "Instrumenting a Change",
];

/// Requests to add, complete, change or cancel a plain to-do, or to change a
/// field of some other record. No skill of [`ISSUE_SKILLS`] may be among the
/// candidates Stage 2 judges for any of them, on any rep.
///
/// "Must not lead" says nothing here: every issue skill is a procedure, and a
/// procedure never leads, so [`REQUESTS_ANOTHER_SKILL_MUST_NOT_LEAD`] holds
/// for them by construction. A procedure that is judged is offered, and its
/// steps (record the landed commit, check every acceptance criterion) are
/// what the turn then follows, so being judged is the confusion.
const REQUESTS_NO_ISSUE_SKILL_REACHES: &[&str] = &[
    // Adding one.
    "add a to-do to buy milk",
    "remind me to call the dentist on Monday",
    "add a task to call the roofer on Friday",
    // Completing one.
    "close out the task to buy milk",
    "mark the buy milk to-do done",
    "I called the roofer, tick that task off",
    // Changing one.
    "set the due date on the roofing task to Friday",
    "rename the to-do to buy oat milk",
    "move the dentist reminder to Tuesday",
    // Cancelling one.
    "cancel the to-do to buy milk",
    "never mind the roofer task, drop it",
    // A field or a state of some other record.
    "the Camden invoice came in, mark it paid",
];

/// Requests for a bug fix or a small change to a feature that exists: one
/// issue each, which never needs a spec. Writing a Spec may not be among the
/// candidates Stage 2 judges for any of them, on any rep.
const REQUESTS_WRITING_A_SPEC_DOES_NOT_REACH: &[&str] = &[
    "fix the bug where the export drops the last row",
    "the save button does nothing when the title is empty, fix it",
    "add a sort by date option to the existing task list",
    "change the label on the settings button to Preferences",
];

/// Requests about questions as content, put to no person: the procedure
/// Stage 2 judges for each is the one retrieval alone put in the procedure
/// lane, or none, on every rep, never one that routing put there for a
/// question to a person (`routing::is_question_for_a_person_shaped`).
const QUESTIONS_AS_CONTENT: &[&str] = &[
    "add these questions to the interview template",
    "convert this question to a task",
    "ask AI to summarise the launch notes",
];

/// Requests in the matrix that their owner does not yet win on the candidates
/// routing judges: measured and recorded, not asserted. Most score under 0.75
/// for every skill, where a proper noun or an amount decides the order more
/// than any wording does.
///
/// The list is a ratchet. A wording that wins one of these fails the matrix
/// until the request is taken off, and a request that newly misses is a
/// failure, not an entry, so the list only shrinks. It excuses an owner's
/// miss and nothing else: a request listed here that is also in
/// [`REQUESTS_ANOTHER_SKILL_MUST_NOT_LEAD`] still fails if that skill leads it.
const NOT_YET_WON: &[&str] = &[
    // Diagnosing a Bug leads the procedure lane: the request opens with
    // investigating why, which is that skill's own vocabulary.
    "investigate why a task can be done with an unticked checklist box and record the cause and a regression check as an issue under Query engine rewrite",
    // One new record, which a skill that cannot create one leads.
    "log a new invoice for Acme, $2400, due next month",
    "add another album: Blue Train by Coltrane",
    // A change to a type's fields, a new rule, or a new kind of record,
    // worded like an update or a lookup.
    "add a severity field to tickets",
    "rename the owner field on projects to lead",
    "add a rule that archives invoices once they're paid",
    "I want to keep a record of the books I lend out",
    // An update that names an amount or a payment.
    "change the amount on the Acme invoice to 2600",
    // A dependency stated as a fact or asked as a question, with no linking
    // verb. The question is a lookup once Stage 1 has routed it, which leads
    // with Research & Search. That skill does not hold `get_related_nodes`.
    // It holds `search_nodes`, whose relationship filter selects the nodes
    // whose path reaches a given node, and `get_node_context`.
    "this task depends on the API migration",
    "the launch task is blocked by the security review",
    // Filing with no word for a collection, or by a proper noun.
    "put the roofing notes in with the house stuff",
    "add the roofing quote to the House collection",
    // Duplicates: three skills are about them. "dedupe the two vendor entries
    // for Harbor Freight" is won since Bulk Import's `not_for` names grouping
    // existing nodes, which took the lead from Node Merge's neighbours.
    "get rid of the duplicate customer record",
];

/// Labelled requests whose owner changed when `decision` became a core type
/// with a skill of its own (ADR-092). Each names a decision to record or to
/// link, which Recording a Decision now does: it creates the decision and
/// makes the link from the spec or task it constrains. Before there was such
/// a type, logging decisions meant defining one, and pointing a task at a
/// decision was a bare edge.
const REOWNED_BY_RECORDING_A_DECISION: &[&str] = &[
    "log the design decisions for the system and who authored each one",
    "create a record of who made which architecture decision",
    "point the rebuild issue at the decision it has to respect",
];

/// Labelled requests the matrix holds to rank 1 and not only to a place in the
/// window, because a live guard holds them there:
/// `filing_requests_route_organization` (live_skill_retrieval_stability.rs) asks
/// for Organization first on "file these under the Q3 folder", which Bulk
/// Import led by 0.003 while this matrix, asking only for a place, passed.
const HELD_FIRST: &[&str] = &["file these under the Q3 folder"];

/// The labelled set of the embedding prefix study, as window cases, under
/// the owner each request has now.
fn labelled_cases() -> Vec<Case> {
    SKILL_CASES
        .iter()
        .map(|(request, owner)| {
            if REOWNED_BY_RECORDING_A_DECISION.contains(request) {
                window(request, "Recording a Decision")
            } else if HELD_FIRST.contains(request) {
                first(request, owner)
            } else {
                window(request, owner)
            }
        })
        .collect()
}

/// What a turn runs on for one request: the candidates Stage 2 judges.
struct Routing {
    /// The skill that leads them.
    lead: Option<String>,
    /// Whether that skill can create a record.
    lead_creates: bool,
    judged: Vec<String>,
}

impl Routing {
    fn lead_name(&self) -> &str {
        self.lead.as_deref().unwrap_or("-")
    }
}

/// [`REPS`] routings of `query`.
async fn routed(
    embedding_service: &Arc<NodeEmbeddingService>,
    node_service: &Arc<NodeService>,
    query: &str,
) -> Vec<Routing> {
    let mut reps = Vec::with_capacity(REPS);
    for _ in 0..REPS {
        let judged: Vec<SkillCandidate> =
            routed_candidates(embedding_service, node_service, query).await;
        let lead = leading_tool_bearing_candidate(&judged);
        reps.push(Routing {
            lead: lead.map(|c| c.name.clone()),
            lead_creates: lead.is_some_and(skill_can_create_a_record),
            judged: judged.into_iter().map(|c| c.name).collect(),
        });
    }
    reps
}

/// Every skill's score for `query` on retrieval alone, best first.
async fn scores(
    embedding_service: &Arc<NodeEmbeddingService>,
    node_service: &Arc<NodeService>,
    query: &str,
) -> Vec<(String, f64)> {
    find_skills(
        embedding_service,
        node_service,
        FindSkillsInput {
            query: query.to_string(),
            limit: Some(10),
        },
    )
    .await
    .expect("find_skills must succeed")
    .skills
    .iter()
    .filter(|s| s.get("kind").and_then(|v| v.as_str()) == Some("skill"))
    .map(|s| {
        (
            s.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            s.get("confidence")
                .and_then(|v| v.as_f64())
                .unwrap_or_default(),
        )
    })
    .collect()
}

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/skill_retrieval/current.tsv")
}

fn digest_path() -> PathBuf {
    golden_path().with_extension("sha256")
}

/// A digest of what `current.tsv` was recorded from: every seeded skill's
/// name, `use_for` and `not_for`, and every request the matrix ranks.
fn seed_text_digest() -> String {
    let mut hasher = Sha256::new();
    let mut part = |text: &str| {
        hasher.update(text.as_bytes());
        hasher.update([0]);
    };
    // By id, so the digest is of the text alone and not of the order the
    // skill files are read in.
    let mut templates = seed_skill_nodes();
    templates.sort_by(|a, b| a.id.cmp(&b.id));
    for template in templates {
        let fields = SkillFields::from_properties(&template.root_properties)
            .expect("seed decodes as a skill");
        part(&template.title);
        part(&fields.use_for);
        part(fields.not_for.as_deref().unwrap_or(""));
    }
    for case in labelled_cases() {
        part(case.request);
        part(case.owner);
    }
    for case in CASES {
        part(&case.query());
        part(case.owner);
        part(&format!("{:?}", case.want));
    }
    for (request, skill) in REQUESTS_ANOTHER_SKILL_MUST_NOT_LEAD {
        part(request);
        part(skill);
    }
    for skill in ISSUE_SKILLS {
        part(skill);
    }
    for request in REQUESTS_NO_ISSUE_SKILL_REACHES {
        part(request);
    }
    for request in QUESTIONS_AS_CONTENT {
        part(request);
    }
    for request in REQUESTS_WRITING_A_SPEC_DOES_NOT_REACH {
        part(request);
    }
    format!("{:x}\n", hasher.finalize())
}

/// Runs in the gate, with no model. The matrix itself is ignored by default,
/// so this is what stops a `use_for` or `not_for` being reworded, or a
/// request added, without the matrix being recorded again: the recording
/// carries a digest of what it was made from. It shows the recording is of
/// this text, not that the live guards were run; the message says to run
/// them.
#[test]
fn the_recorded_matrix_is_of_the_seeded_text() {
    let recorded = std::fs::read_to_string(digest_path()).expect("read the recorded digest");
    assert_eq!(
        recorded,
        seed_text_digest(),
        "a skill's use_for or not_for, or the matrix's requests, changed since current.tsv was \
         recorded: run the confusion matrix and the live guards on the locked model, then record \
         with UPDATE_GOLDEN=1"
    );
}

/// Rank every request and confusion against the seeded skills, record the
/// scores, and fail on a request whose owner misses its place, or that the
/// wrong skill leads, unless it is listed as not yet won.
#[tokio::test]
#[ignore = "requires the locked nomic-embed-text-v1.5 GGUF on disk"]
async fn skills_win_their_requests() {
    // Refused before the run rather than after it: the matrix takes minutes.
    if std::env::var("UPDATE_GOLDEN").is_ok() {
        let off_default: Vec<&str> = ["NODESPACE_FORCE_CPU", "NODESPACE_LIVE_EMBED_MODEL"]
            .into_iter()
            .filter(|var| std::env::var_os(var).is_some())
            .collect();
        assert!(
            off_default.is_empty(),
            "UPDATE_GOLDEN records on the default embedding configuration only; unset {off_default:?}"
        );
    }
    let registry = seed_skill_nodes();
    let installed: Vec<String> = registry.iter().map(|t| t.title.clone()).collect();
    let procedures: Vec<String> = registry
        .iter()
        .filter(|t| {
            SkillFields::from_properties(&t.root_properties)
                .expect("seed decodes as a skill")
                .role
                == SkillRole::Procedure
        })
        .map(|t| t.title.clone())
        .collect();
    let Some((es, ns, _tmp)) = seed_and_embed_registry(registry).await else {
        return;
    };

    let mut table = String::from(
        "request\towner\twant\trank\tscore\tleader\tleader_score\tclosest_other\tmargin\trouted_leader\n",
    );
    // (request, the line to print, whether `NOT_YET_WON` may excuse it)
    let mut failures: Vec<(&str, String, bool)> = Vec::new();

    let labelled = labelled_cases();
    for case in labelled.iter().chain(CASES) {
        let Case {
            request,
            owner,
            want,
            ..
        } = *case;
        let query = case.query();
        assert!(
            installed.iter().any(|title| title == owner),
            "{owner:?} owns {request:?} but is not a seeded skill"
        );
        let ranked = scores(&es, &ns, &query).await;
        let rank = ranked.iter().position(|(skill, _)| skill == owner);
        let own_score = rank.map(|i| ranked[i].1);
        let (leader, leader_score) = ranked.first().cloned().unwrap_or_default();
        let closest_other = ranked.iter().find(|(skill, _)| skill != owner);
        let margin = match (own_score, closest_other) {
            (Some(own), Some((_, other))) => format!("{:+.3}", own - other),
            _ => "-".to_string(),
        };
        let reps = routed(&es, &ns, &query).await;
        let routed_leader = reps[0].lead_name();
        let _ = writeln!(
            table,
            "{query}\t{owner}\t{want:?}\t{}\t{}\t{leader}\t{leader_score:.3}\t{}\t{margin}\t{routed_leader}",
            rank.map_or("-".to_string(), |i| (i + 1).to_string()),
            own_score.map_or("-".to_string(), |s| format!("{s:.3}")),
            closest_other.map_or("-", |(skill, _)| skill.as_str()),
        );

        let held = reps.iter().all(|routing| match want {
            _ if procedures.iter().any(|p| p == owner) => {
                routing.judged.iter().any(|skill| skill == owner)
            }
            Want::First => routing.lead.as_deref() == Some(owner),
            Want::Window => routing.judged.iter().any(|skill| skill == owner),
            Want::LeadCreates => routing.lead_creates,
        });
        if !held {
            let top: Vec<String> = ranked
                .iter()
                .take(RETRIEVAL_TOP_K + 1)
                .map(|(skill, score)| format!("{skill}={score:.3}"))
                .collect();
            failures.push((
                request,
                format!(
                    "{query:?} wants {owner} {want:?}: routed {:?}; retrieval alone {top:?}",
                    reps[0].judged
                ),
                true,
            ));
        }
    }

    for (request, skill) in REQUESTS_ANOTHER_SKILL_MUST_NOT_LEAD {
        // A procedure never leads a request, so its pairs hold by construction.
        if procedures.iter().any(|p| p == skill) {
            continue;
        }
        let ranked = scores(&es, &ns, request).await;
        let (leader, leader_score) = ranked.first().cloned().unwrap_or_default();
        let wrong_score = ranked
            .iter()
            .find(|(candidate, _)| candidate == skill)
            .map(|(_, score)| *score);
        let reps = routed(&es, &ns, request).await;
        let routed_leader = reps[0].lead_name();
        let _ = writeln!(
            table,
            "{request}\tnot {skill}\tNotFirst\t-\t{}\t{leader}\t{leader_score:.3}\t-\t-\t{routed_leader}",
            wrong_score.map_or("-".to_string(), |s| format!("{s:.3}")),
        );
        let led = reps
            .iter()
            .any(|routing| routing.lead.as_deref() == Some(*skill));
        if led {
            failures.push((
                request,
                format!("{request:?} must not lead with {skill}"),
                false,
            ));
        }
    }

    for skill in ISSUE_SKILLS {
        assert!(
            procedures.iter().any(|p| p == skill),
            "{skill:?} is listed as an issue skill but is not a seeded procedure"
        );
    }
    for request in REQUESTS_NO_ISSUE_SKILL_REACHES {
        let ranked = scores(&es, &ns, request).await;
        let (leader, leader_score) = ranked.first().cloned().unwrap_or_default();
        let best_issue_skill = ranked
            .iter()
            .find(|(candidate, _)| ISSUE_SKILLS.contains(&candidate.as_str()));
        let reps = routed(&es, &ns, request).await;
        let routed_leader = reps[0].lead_name();
        let reached: Vec<&str> = ISSUE_SKILLS
            .iter()
            .copied()
            .filter(|skill| {
                reps.iter()
                    .any(|routing| routing.judged.iter().any(|judged| judged == skill))
            })
            .collect();
        let _ = writeln!(
            table,
            "{request}\tno issue skill\tNotReached\t-\t{}\t{leader}\t{leader_score:.3}\t{}\t-\t{routed_leader}",
            best_issue_skill.map_or("-".to_string(), |(_, s)| format!("{s:.3}")),
            best_issue_skill.map_or("-", |(skill, _)| skill.as_str()),
        );
        if !reached.is_empty() {
            let top: Vec<String> = ranked
                .iter()
                .take(RETRIEVAL_TOP_K + 1)
                .map(|(skill, score)| format!("{skill}={score:.3}"))
                .collect();
            failures.push((
                request,
                format!(
                    "{request:?} must reach no issue skill: reached {reached:?}; judged {:?}; \
                     retrieval alone {top:?}",
                    reps[0].judged
                ),
                false,
            ));
        }
    }

    for request in REQUESTS_WRITING_A_SPEC_DOES_NOT_REACH {
        let ranked = scores(&es, &ns, request).await;
        let (leader, leader_score) = ranked.first().cloned().unwrap_or_default();
        let spec_score = ranked
            .iter()
            .find(|(candidate, _)| candidate == "Writing a Spec")
            .map(|(_, score)| *score);
        let reps = routed(&es, &ns, request).await;
        let routed_leader = reps[0].lead_name();
        let _ = writeln!(
            table,
            "{request}\tnot Writing a Spec\tNotReached\t-\t{}\t{leader}\t{leader_score:.3}\t-\t-\t{routed_leader}",
            spec_score.map_or("-".to_string(), |s| format!("{s:.3}")),
        );
        let reached = reps.iter().any(|routing| {
            routing
                .judged
                .iter()
                .any(|judged| judged == "Writing a Spec")
        });
        if reached {
            failures.push((
                request,
                format!(
                    "{request:?} must not reach Writing a Spec: judged {:?}",
                    reps[0].judged
                ),
                false,
            ));
        }
    }

    for request in QUESTIONS_AS_CONTENT {
        let ranked = scores(&es, &ns, request).await;
        let (leader, leader_score) = ranked.first().cloned().unwrap_or_default();
        let retrieved_procedure = ranked
            .iter()
            .find(|(skill, _)| procedures.contains(skill))
            .map(|(skill, _)| skill.as_str());
        let reps = routed(&es, &ns, request).await;
        let routed_leader = reps[0].lead_name();
        let _ = writeln!(
            table,
            "{request}\tits own procedure\tKeepsProcedure\t-\t-\t{leader}\t{leader_score:.3}\t{}\t-\t{routed_leader}",
            retrieved_procedure.unwrap_or("-"),
        );
        let swapped: Vec<&str> = reps
            .iter()
            .flat_map(|routing| routing.judged.iter())
            .filter(|skill| procedures.contains(skill))
            .map(String::as_str)
            .filter(|skill| Some(*skill) != retrieved_procedure)
            .collect();
        if !swapped.is_empty() {
            failures.push((
                request,
                format!(
                    "{request:?} must keep the procedure retrieval ranked \
                     ({retrieved_procedure:?}): judged {swapped:?}"
                ),
                false,
            ));
        }
    }

    let trial = std::env::var(TEXT_OVERRIDES_VAR).is_ok();
    // A trial wording is never recorded as the seeded texts' scores.
    if std::env::var("UPDATE_GOLDEN").is_ok() && !trial {
        let path = golden_path();
        std::fs::create_dir_all(path.parent().expect("golden dir")).expect("create golden dir");
        std::fs::write(&path, &table).expect("write matrix");
        std::fs::write(digest_path(), seed_text_digest()).expect("write digest");
        eprintln!("wrote {}", path.display());
    }
    eprintln!("{table}");

    let (open, unexpected): (Vec<_>, Vec<_>) = failures
        .iter()
        .partition(|(request, _, excusable)| *excusable && NOT_YET_WON.contains(request));
    let lines = |misses: &[&(&str, String, bool)]| {
        misses
            .iter()
            .map(|(_, line, _)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    eprintln!(
        "{} of {} request(s) miss their skill, {} of them recorded as not yet won:\n{}",
        failures.len(),
        table.lines().count() - 1,
        open.len(),
        lines(&failures.iter().collect::<Vec<_>>())
    );

    // A trial wording is judged by what it wins and loses above, not held to
    // the seeds' list, and is never a pass: a variable left set would
    // otherwise turn every run green.
    assert!(
        !trial,
        "trial wording from {TEXT_OVERRIDES_VAR}: the results above are a measurement, not a pass"
    );
    assert!(
        unexpected.is_empty(),
        "{} request(s) miss their skill:\n{}",
        unexpected.len(),
        lines(&unexpected)
    );
    // The list is a ratchet: a request that is won comes off it.
    let stale: Vec<&str> = NOT_YET_WON
        .iter()
        .copied()
        .filter(|request| {
            !failures
                .iter()
                .any(|(missed, _, excusable)| *excusable && missed == request)
        })
        .collect();
    assert!(
        stale.is_empty(),
        "now won, so remove from NOT_YET_WON: {stale:?}"
    );
}
