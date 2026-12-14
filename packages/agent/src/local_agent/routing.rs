//! Two-stage skill-mediated routing (ADR-038).
//!
//! The model reaches capabilities through skills discovered by semantic
//! retrieval, with the LLM judging at two gates and an explicit clarification
//! fallback. Retrieval itself is a deterministic system step the model does
//! not perform, which is where the candidate count is bounded and the trust
//! filter applies.
//!
//! ```text
//! Stage 1 (model):  emit EITHER a search query OR a clarification request
//!                   — a structural choice, not a confidence number
//! [system step]:    semantic retrieval over the skill registry → top-K,
//!                   score-gated. NOT a model tool call.
//! Stage 2 (model):  judge the candidates against the intent → pick one and
//!                   act, or clarify with the candidates as concrete options
//! ```
//!
//! ADR-038 rejects the single-turn pull (handing the model a `search_skills`
//! tool and letting it call retrieval itself), because that removes the
//! system's ability to bound K and enforce the trust boundary.

use crate::agent_types::SkillCandidate;
use nodespace_core::models::SkillRole;
use nodespace_core::ops::context_ops::EXISTING_SCHEMAS_HEADER;
use nodespace_nlp_engine::{ToolCallRaw, ToolDefinition};
use serde::Deserialize;

use super::tools::Tool;

/// How many skill candidates retrieval may return.
///
/// This is the bound ADR-038 requires the system — not the model — to own.
/// Three is enough to offer a real choice at Stage 2 (and to name concrete
/// options in a clarification) while keeping the injected instruction payload
/// small, since each candidate carries its full instruction subtree.
pub const RETRIEVAL_TOP_K: usize = 3;

/// How many candidates retrieval is asked for: one more than Stage 2 judges by
/// default, so [`select_candidates`] has a write skill to restore when a
/// read-only one took its place.
pub const RETRIEVAL_FETCH: usize = RETRIEVAL_TOP_K + 1;

/// The candidates Stage 2 judges, chosen from retrieval's ranking.
///
/// The first [`RETRIEVAL_TOP_K`], plus the next one when a read-only skill
/// that does not lead the turn sits among them and the next one can write.
///
/// A read-only skill's vocabulary is the broadest in the registry — every
/// request is about something stored — so it places on turns it does not
/// lead, and each place it takes is one a write skill loses. That costs more
/// than a rank: a write tool is reachable from only one or two skills, so the
/// skill that falls to fourth takes the turn's write tool with it. Measured on
/// the locked embedding model, "keep track of decisions behind each feature"
/// ranked Graph Editing, Research & Search, Organization, Schema Creation: the
/// lookup placed second and `create_schema` left the surface.
///
/// The bound this relaxes is the one [`RETRIEVAL_TOP_K`] exists for, the
/// number of things a turn can be led to *do*. A read-only candidate adds
/// nothing to that, so it is not counted against the skills that do. The
/// payload bound moves by at most one candidate: never more than
/// [`RETRIEVAL_FETCH`] are judged.
///
/// A lookup that leads keeps its place and takes no extra: the turn is a
/// lookup, and the write skills behind it are the ordinary runners-up. A
/// second read-only skill placing behind it still counts as one that took a
/// write skill's place.
///
/// The procedure lane (ADR-038) adds the best procedure after those, outside
/// the bound: it takes no place from a tool skill. Only a procedure about the
/// turn's types is added ([`procedure_fits_the_turn`]); `named_types` are the
/// types the message names, as Stage 1's prompt lists them.
///
/// The types the tool skills carry include retrieval's guess for a skill that
/// links to none ([`turn_types`]). A procedure the guess alone would drop
/// still joins when it scores at least as high as every tool skill chosen:
/// the request is about it more than about anything the guess stands for.
/// Measured on the locked models in a workspace holding `feature-spec` and
/// `planning-cycle`, "raise the unticked checklist box ... as a task in Query
/// engine rewrite" ranked Creating an Issue at 0.930 over Graph Editing at
/// 0.909 and was routed to no procedure, 0 of 3; with this rule, 3 of 3.
/// Letting every such procedure join instead added Recording a Decision
/// (0.787) to "organize my design docs" under Organization (0.934), and the
/// turn stopped asking which documents were meant, 0 of 3.
///
/// `ranked` must be sorted by score, descending, as `agent_loop`'s `route`
/// leaves it.
pub fn select_candidates_naming(
    ranked: Vec<SkillCandidate>,
    named_types: &[String],
) -> Vec<SkillCandidate> {
    let (procedures, ranked): (Vec<_>, Vec<_>) = ranked
        .into_iter()
        .partition(|c| c.role == SkillRole::Procedure);
    let mut chosen = select_tool_candidates(ranked);
    let carried = type_ids(chosen.iter());
    // Only guesses carried: a procedure the guess would drop is weighed by
    // its score instead. A type in play (linked or named) still decides.
    let only_guessed = turn_types(&chosen, named_types).is_empty();
    let tool_lead = chosen.iter().map(|c| c.score).fold(f32::MIN, f32::max);
    chosen.extend(
        procedures
            .into_iter()
            .filter(|p| {
                procedure_fits_the_turn(p, &carried, named_types)
                    || (only_guessed && p.score >= tool_lead)
            })
            .take(1),
    );
    chosen
}

/// [`select_candidates_naming`] for a message that names no type.
pub fn select_candidates(ranked: Vec<SkillCandidate>) -> Vec<SkillCandidate> {
    select_candidates_naming(ranked, &[])
}

/// Whether `procedure` may join a turn whose tool skills carry the types
/// `in_play` and whose message names `named_types`: it links to no schema,
/// the turn carries no type, or one of the types it links to is in play or
/// named. Names are compared as schema ids are normalised, so "Feature Spec"
/// is `feature-spec`.
///
/// A procedure linked to its types is written for records of those types,
/// and its rules hold for them alone. Retrieval places one on a request about
/// another type when the words are close: measured on the locked embedding
/// model, "delete the resolved incidents" ranked Editing an Issue (0.925)
/// above Node Deletion (0.904), and its rules beside Node Deletion's ("an
/// issue is cancelled, not deleted", "ask the user first") left the locked
/// model asking for ids and calling no tool, three times in three. With the
/// turn's types read off the tool skills (here only `incident`), the
/// procedure is not offered and the deletion searches and acts. No wording
/// of its `use_for` or `not_for` moved its score by more than 0.008.
///
/// The tool skills' types alone are not enough: in the routing eval, "Add a
/// spec for offline sync that's due for sign-off next Friday" carried only
/// the user's `feature-spec`, and Writing a Spec, linked to `spec`, the type
/// the message names, was dropped. So a named type counts as well.
fn procedure_fits_the_turn(
    procedure: &SkillCandidate,
    in_play: &[String],
    named_types: &[String],
) -> bool {
    if !procedure.schemas_linked || in_play.is_empty() {
        return true;
    }
    let normalize = nodespace_core::services::normalize_schema_id;
    let named: Vec<String> = named_types.iter().map(|t| normalize(t)).collect();
    type_ids(std::iter::once(procedure))
        .iter()
        .any(|t| in_play.contains(t) || named.contains(&normalize(t)))
}

/// The types the tool skills `chosen` put in play: every type a skill linked
/// to its schemas carries, and of the types an unlinked skill carries, those
/// the message names (`named_types`).
///
/// An unlinked skill carries retrieval's fallback: the type the query names,
/// or else the first few of the user's own types. The first is a fact about
/// the request; the second is a guess, and the same guess on every turn of a
/// workspace. Counted as in play, it dropped every procedure linked to other
/// types: once a workspace held `feature-spec` and `planning-cycle`, "raise
/// the unticked checklist box on the release branch as a task in Query
/// engine rewrite" was routed to no procedure, though retrieval ranked
/// Creating an Issue first (0.930), because Graph Editing and Node Creation
/// carried those two types.
fn turn_types(chosen: &[SkillCandidate], named_types: &[String]) -> Vec<String> {
    let normalize = nodespace_core::services::normalize_schema_id;
    let named: Vec<String> = named_types.iter().map(|t| normalize(t)).collect();
    let mut in_play = type_ids(chosen.iter().filter(|c| c.schemas_linked));
    for t in type_ids(chosen.iter().filter(|c| !c.schemas_linked)) {
        if named.contains(&normalize(&t)) && !in_play.contains(&t) {
            in_play.push(t);
        }
    }
    in_play
}

/// [`select_candidates`] over the tool lane alone.
fn select_tool_candidates(mut ranked: Vec<SkillCandidate>) -> Vec<SkillCandidate> {
    let leader_id = leading_tool_bearing_candidate(&ranked[..ranked.len().min(RETRIEVAL_TOP_K)])
        .map(|c| c.id.clone());
    let lookup_took_a_place = ranked.iter().take(RETRIEVAL_TOP_K).any(|c| {
        is_tool_bearing_contender(c) && !skill_is_mutating(c) && Some(&c.id) != leader_id.as_ref()
    });
    // The same eligibility the first three are held to: a fourth candidate
    // below its own bar would be kept and then never rendered or offered.
    let next_can_write = ranked
        .get(RETRIEVAL_TOP_K)
        .is_some_and(|c| is_tool_bearing_contender(c) && skill_is_mutating(c));
    let keep = if lookup_took_a_place && next_can_write {
        RETRIEVAL_FETCH
    } else {
        RETRIEVAL_TOP_K
    };
    ranked.truncate(keep);
    ranked
}

/// Minimum retrieval score for a **read-only** skill to be actionable.
///
/// The mechanical half of the Stage-2 gate. The model's yes/no on the
/// candidate is the other, independently-sourced half; both must pass.
///
/// **Deliberately permissive, and not yet tuned.** Tuning requires an eval
/// that can distinguish a model failure from a harness failure, which the
/// agent matrix currently cannot do. Until that lands, a stricter value would
/// be tightening against an untested target: it would silently hide the long
/// tail, and no measurement would show the loss. Raise this only alongside a
/// measurement that demonstrates the tail being hidden is genuinely noise.
///
/// Note this is a different constant from `skill_ops::SKILL_SEARCH_THRESHOLD`,
/// which stays at `0.0` on purpose: retrieval still *returns* the long tail so
/// the judged gate can see it, and this bar decides what is *actionable*.
/// One gate filters, the other judges.
pub const READ_SKILL_SCORE_BAR: f32 = 0.15;

/// Minimum retrieval score for a **mutating** skill to be actionable.
///
/// ADR-038: "the Stage-2 bar is a property of the matched skill, not a single
/// global constant. Mutating skills warrant a higher bar than read-only ones,
/// because the expensive error — firing the wrong *mutating* tool — changes
/// the graph." Bias the gate against that error.
///
/// **Deliberately permissive, and not yet tuned** — see
/// [`READ_SKILL_SCORE_BAR`]. The ordering (mutating strictly above read-only)
/// is the load-bearing property here; the absolute values are placeholders
/// awaiting a diagnostic eval.
pub const MUTATING_SKILL_SCORE_BAR: f32 = 0.30;

/// Minimum retrieval score for a skill that can **irreversibly remove user
/// data** to be actionable.
///
/// The top rung of the blast-radius ladder ADR-038 describes: read-only <
/// mutating < destructive. The ADR states the bar "is a property of the
/// matched skill, not a single global constant" and that the gates should be
/// biased against the expensive error; deleting the node a user meant to
/// update is the one error in this system that cannot be walked back, so it
/// sits above the general mutating bar rather than sharing it.
///
/// **This value is an untuned placeholder, and knowingly so.**
/// [`READ_SKILL_SCORE_BAR`] and [`MUTATING_SKILL_SCORE_BAR`] carry the same
/// caveat, for the same reason: tuning needs an eval that can separate a model
/// failure from a harness failure. This rung was added to stop a weak
/// destructive match winning rank-1 on requests with no deletion intent —
/// `Node Deletion` was measured as a retrieved candidate on 11 turns across 5
/// scenarios whose prompts marked a status, recorded a decision, set a due
/// date, and asked a question, ranking first on three of them. It was chosen
/// structurally (clearly above the mutating bar, well below the score a
/// genuine "delete X" match earns), not measured against live embeddings.
///
/// The *ordering* is the load-bearing property and is asserted in tests. If a
/// real deletion request is ever seen failing to route, this constant is the
/// first thing to revisit.
pub const DESTRUCTIVE_SKILL_SCORE_BAR: f32 = 0.45;

/// Stage-1's structural choice, recovered from which tool the model called.
///
/// ADR-038 rejects gating on a self-reported confidence number: a numeric
/// self-rating from a small model is not calibrated and invites anchoring.
/// The choice is therefore *which typed tool* the model calls, which
/// is also the channel measured strongest for structured output — a tool
/// schema, rather than prose the model must be trusted to follow.
#[derive(Debug, Clone, PartialEq)]
pub enum RouteDecision {
    /// The model formed a search query; run retrieval on it.
    Query(String),
    /// The model could not form a query and asked to clarify.
    Clarify {
        /// The specific question to put to the user.
        question: String,
        /// Concrete options to offer. ADR-038: a bare "what do you mean?" is
        /// the failure mode to avoid.
        options: Vec<String>,
    },
    /// The user asked about something they may have stored, or asked for it
    /// to be found. Carries the topic to look up, in their words.
    Lookup(String),
    /// The request bundles multiple distinct, unambiguous intents —
    /// one query per intent, each re-entering retrieval independently the
    /// same way a single `Query` does. Not for a single intent expressed
    /// verbosely, and not a substitute for `Clarify` when the request is
    /// genuinely ambiguous rather than compound.
    Multi(Vec<String>),
}

/// Wire name of the Stage-1 tool that emits a search query.
pub const ROUTE_QUERY_TOOL: &str = "route_query";
/// Wire name of the Stage-1 tool that requests clarification.
pub const ROUTE_CLARIFY_TOOL: &str = "route_clarify";
/// Wire name of the Stage-1 tool that emits multiple per-intent queries.
pub const ROUTE_MULTI_TOOL: &str = "route_multi";
/// Wire name of the Stage-1 tool that names a topic to look up.
pub const ROUTE_LOOKUP_TOOL: &str = "route_lookup";

/// Whether `message` has the shape of a lookup: it ends with a question
/// mark, or opens with a question word or a retrieval verb.
///
/// This does not decide a route. It decides three things around one:
///
/// - whether Stage 1 is asked about the message alone before it is asked
///   about the message in context. The model makes the call either way, and a
///   message misread here costs one short generation, or is routed exactly as
///   it was before this existed;
/// - whether Stage 2 is shown the list of the agent's skills
///   ([`render_skill_names_for_prompt`]), which only a question or a find
///   request can be about. A message misread here gets the list it had no use
///   for, or asks about skills without it and is answered from the routed
///   procedures alone;
/// - whether a prose reply is put back to act, in an intent that composed no
///   clarification (see the re-prompt in `agent_loop`). Here a misread changes
///   the reply: a request that only ends in a question mark, answered with a
///   prose question, is not put back. It was measured against the case it was
///   added for, a question answered correctly and then re-prompted into a
///   search, and that trade is recorded in ADR-038.
///
/// English only, and deliberately loose: "could you add a task?" and "find
/// and delete the old notes" both have the shape and are not lookups, which
/// the first pass says.
pub fn is_lookup_shaped(message: &str) -> bool {
    const OPENERS: [&str; 16] = [
        // question words
        "how", "what", "why", "when", "where", "who", "which", // retrieval verbs
        "find", "search", "look", "locate", "list", "show", "explain", "describe", "tell",
    ];
    let message = message.trim();
    // The full-width form is what a CJK keyboard types.
    if message.ends_with(['?', '？']) {
        return true;
    }
    let first_word: String = message
        .chars()
        .take_while(|c| c.is_alphabetic())
        .flat_map(char::to_lowercase)
        .collect();
    OPENERS.contains(&first_word.as_str())
}

/// Whether Stage 1 is asked about the message by itself before it is asked
/// about the message blended with the turns ahead of it.
///
/// Three conditions, all structural:
///
/// - there are turns ahead of it (`blended_query` differs from the message),
///   or the two passes would be the same question asked twice;
/// - the message is shaped like a lookup;
/// - it is not the answer to a clarifying question. That message has the
///   least routing signal of any by itself — "the client ones?" — and it is
///   the one turn that must be read in the light of what was asked.
///
/// The loop and the live Stage-1 tests both call this, so what the tests
/// measure is the gate the loop runs.
pub fn asks_about_the_message_first(
    blended_query: &str,
    message: &str,
    answering_a_clarification: bool,
) -> bool {
    !answering_a_clarification && blended_query != message && is_lookup_shaped(message)
}

/// Whether `message` asks about what the workspace holds: a question that
/// opens with a question word and is not about the assistant.
///
/// "How do we onboard a new reviewer?" is one. Four things are not, each for
/// a reason:
///
/// - a message that does not end in a question mark. "When the review is
///   done, mark it signed off" and "Which reminds me, add a note about the
///   offsite" open with the same words and ask for a write. Three openings
///   are read as a question without the mark, provided no word in the message
///   names a change: "tell me" / "let me know" before the question word,
///   "how many" / "how much", and a polite request to read ("could you check
///   the status of …", "please list …"). Left to Stage 1, those questions
///   were routed as queries and carried the write skills and tools, which was
///   about three times the prompt for the same answer;
/// - a suggestion: "How about a task for that?", "What about adding Harbour
///   as a planning cycle?", "What if we moved it?", "Why not close it?",
///   "Why don't we close it?";
/// - a question about the assistant, whether it says "you" ("Which skills do
///   you have?") or names what the assistant has ("What skills are
///   available?"). Nothing the user stored answers it, and the routing tools
///   send it elsewhere;
/// - a request that only ends in a question mark ("Could you add a task?"),
///   which opens with no question word.
///
/// English only, and narrower than [`is_lookup_shaped`] on purpose, because
/// this one does decide a route (see [`decision_on_the_message_alone`]). A
/// message it leaves out is routed as Stage 1 routed it.
///
/// Each test is of the words, not of what they mean, so it leaves out
/// questions that are about the workspace: one typed without its question
/// mark ("how do we onboard a new reviewer"), and one whose subject is a
/// skill, a tool or an assistant the user keeps records of ("Which tool do we
/// use for deploys?").
///
/// What it lets through that is not about the workspace is a general
/// question ("What's the weather like in Tokyo today?"), where a query from
/// Stage 1 becomes a lookup: the turn searches, finds nothing, and says so,
/// which is the outcome ADR-038 gives a request nothing stored can answer.
pub fn asks_what_the_workspace_holds(message: &str) -> bool {
    const QUESTION_WORDS: [&str; 7] = ["how", "what", "why", "when", "where", "who", "which"];
    // "How about …?", "What if …?", "Why not …?", "Why don't we …?": the
    // second word of a suggestion. "don" is what "don't" splits to.
    const SUGGESTING: [&str; 4] = ["about", "if", "not", "don"];
    const THE_ASSISTANT: [&str; 9] = [
        "you",
        "your",
        "yours",
        "yourself",
        "skill",
        "skills",
        "tool",
        "tools",
        "assistant",
    ];
    // The full-width form is what a CJK keyboard types.
    let marked = message.trim_end().ends_with(['?', '？']);
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let (opening, rest) = split_request_opening(&words);
    let Some((&first, after)) = rest.split_first() else {
        return false;
    };
    if THE_ASSISTANT.iter().any(|w| rest.contains(w)) {
        return false;
    }
    if QUESTION_WORDS.contains(&first) {
        if after
            .first()
            .is_some_and(|second| SUGGESTING.contains(second))
        {
            return false;
        }
        // Without a question mark a question word opens a clause as readily as
        // a question ("When the review is done, mark it signed off"). Three
        // things say it is a question anyway: "tell me" or "let me know" in
        // front of it, "how many" / "how much", which open no clause that
        // asks for a write, and no word in the message that asks for one.
        let counts = first == "how" && after.first().is_some_and(|w| ["many", "much"].contains(w));
        return marked || (!asks_for_a_write(&words) && (opening.asked || counts));
    }
    // A polite request to read, with no question mark and no question word:
    // "Could you check the status of tasks assigned to Anoop". Only when it
    // opens with a request and names a verb that reads, and nothing in it asks
    // for a write ("could you list the tasks and delete the old ones").
    opening.polite
        && !asks_for_a_write(&words)
        && match first {
            "find" | "list" | "show" | "search" | "look" => true,
            "check" => matches!(
                after,
                ["the", "status", ..]
                    | ["on", ..]
                    | ["how", ..]
                    | ["if", ..]
                    | ["whether", ..]
                    | ["what", ..]
            ),
            _ => false,
        }
}

/// Whether `message` opens with a verb that lists or finds ("list the specs
/// we have on sync", "please find the decisions about pricing") and asks for
/// no write. Whether what it lists is a record type is the caller's to say:
/// "list open conflicts" has the same shape.
pub fn asks_only_to_list(message: &str) -> bool {
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let (_, rest) = split_request_opening(&words);
    rest.first()
        .is_some_and(|first| ["find", "list", "show", "search", "look", "locate"].contains(first))
        && !asks_for_a_write(&words)
}

/// How a message opens before the words it asks with.
struct RequestOpening {
    /// "tell me" or "let me know": a question is being put.
    asked: bool,
    /// "could you", "can you", "would you", "will you" or "please".
    polite: bool,
}

/// Split the openings that ask for something off the front of `words`.
fn split_request_opening<'a>(words: &'a [&'a str]) -> (RequestOpening, &'a [&'a str]) {
    let mut opening = RequestOpening {
        asked: false,
        polite: false,
    };
    let mut rest = words;
    loop {
        rest = match rest {
            ["could" | "can" | "would" | "will", "you", tail @ ..] => {
                opening.polite = true;
                tail
            }
            ["please", tail @ ..] => {
                opening.polite = true;
                tail
            }
            ["tell", "me", tail @ ..] => {
                opening.asked = true;
                tail
            }
            ["let", "me", "know", tail @ ..] => {
                opening.asked = true;
                tail
            }
            _ => return (opening, rest),
        };
    }
}

/// Whether any word of the message names a change to the graph. Used only
/// where the message has no question mark to say it is a question.
///
/// The list is closed, so a verb missing from it lets a write through as a
/// read; "then" is in it because a second step is another request. The cost of
/// a miss is a turn that has the read tools only and says it cannot write, and
/// the next message routes on its own.
fn asks_for_a_write(words: &[&str]) -> bool {
    const WRITING: [&str; 37] = [
        "add",
        "create",
        "make",
        "update",
        "change",
        "set",
        "mark",
        "assign",
        "move",
        "delete",
        "remove",
        "archive",
        "rename",
        "close",
        "reopen",
        "link",
        "unassign",
        "complete",
        "finish",
        "fix",
        "edit",
        "tag",
        "schedule",
        "reschedule",
        "cancel",
        "approve",
        "put",
        "send",
        "start",
        "save",
        "write",
        "record",
        "log",
        "copy",
        "merge",
        "restore",
        "then",
    ];
    words.iter().any(|w| WRITING.contains(w))
}

/// Whether `message` names a change to the graph, for a message Stage 1 has
/// already decided is a lookup.
///
/// A word of [`asks_for_a_write`], or an answer to be recorded: "answer" is
/// also a noun ("what did Anoop answer?", "which have been answered?"), so it
/// counts only as a command ("answer it") or as "get it answered" (with an
/// object, so "get the answered questions" is a read), never in a
/// word list the question shapes read.
pub fn asks_for_a_change(message: &str) -> bool {
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let (_, command) = split_request_opening(&words);
    let answers_it = command.first() == Some(&"answer")
        || command
            .iter()
            .position(|w| matches!(*w, "get" | "got"))
            .is_some_and(|i| {
                matches!(command.get(i + 1), Some(&("it" | "them" | "this" | "that")))
                    && command[i + 2..].iter().take(2).any(|w| *w == "answered")
            });
    asks_for_a_write(&words) || answers_it
}

/// The decision for a message Stage 1 was asked about by itself, with no
/// turns ahead of it blended in.
///
/// A question about how something is done names an action, and Stage 1 reads
/// the action. Measured on the locked model, each three times in three: "How
/// do we onboard a new reviewer?" came back as `route_query("onboard a new
/// reviewer")`, and so did the same question about a sponsor, about
/// offboarding a contractor, and about deciding which cycle a slipped spec
/// moves into. Retrieval then matched the skills that write, and the reply
/// was that nothing could be done.
///
/// No wording of the routing tools held. Telling Stage 1 in its prompt that
/// asking how is looking up sent questions about the assistant to a lookup
/// and stopped a compound request being split. Adding "how something is done"
/// to `route_lookup`'s description fixed all four and turned "find the record
/// for the Lisbon offsite" into a query; naming a record on that side put it
/// back and stopped the compound split again.
///
/// So the question is read off the message, as its shape already is
/// ([`asks_about_the_message_first`]): a query for a message that
/// [`asks_what_the_workspace_holds`] is a lookup, of the message itself. Every
/// other decision stands, a clarification and a split included. (A message
/// settled this way is not put to Stage 1 at all: [`lookup_without_stage1`].)
///
/// A message that is only a greeting or thanks ([`is_only_a_greeting`]) asks
/// for nothing, so a lookup or a clarification Stage 1 makes of it is dropped
/// and the turn goes on unrouted, as it does when Stage 1 calls no routing
/// tool. The loop reads the blended decision this way only on a chat's first
/// message, so a greeting later in a chat is decided on the blended view.
/// What Stage 1 does with "hi" moves with the skill names in its prompt:
/// measured on the locked model, it called no routing tool with one seeded
/// list and, with the next, asked whether the user meant to review old
/// documentation or start a technical process.
///
/// A bare request to list or find records of a type the message names
/// ([`asks_only_to_list`]) is a lookup too, decided the same way. Stage 1
/// writes the same query for it as for a list of something that is not a
/// record: measured on the locked model, "list the specs we have on sync"
/// came back as `route_query("list the specs on sync")`, exactly as "list
/// open conflicts" comes back as a query, and retrieval then led the turn
/// with Conflict Journal. Conflicts are not a record type, so whether the
/// message names a type is what tells the two apart. `names_a_type` is
/// whether it names one anywhere (the type line of Stage 1's prompt is not
/// empty), not whether the type is what is listed: "list open conflicts on
/// the spec" is a lookup too, which costs a read-only turn at most.
///
/// A clarification Stage 1 makes of a request for new work
/// ([`is_new_work_shaped`]) is a query of the message itself. Stage 1 sees
/// the skills' names and not what they are for, and measured on the locked
/// model it asked about "I want to add a new feature" and "I want to build a
/// new app" three times in three, offering Authoring a Skill, Creating an
/// Issue and Building and Changing a View and never the spec. The procedure
/// that writes a spec settles what is open with the user itself, so it is
/// where such a request goes to be asked about.
///
/// So is a clarification of a request about what waits on the user
/// ([`asks_what_waits_on_the_user`]): Stage 1 asked which item was meant for
/// "what's waiting on me? go ahead and resolve the open question", offered no
/// skill and no tool, and never looked. The procedure that shows what is
/// waiting reads the user's own queue, so that is where the request goes.
pub fn decision_on_the_message_alone(
    message: &str,
    names_a_type: bool,
    decision: Option<RouteDecision>,
) -> Option<RouteDecision> {
    match decision {
        Some(RouteDecision::Query(_))
            if asks_what_the_workspace_holds(message)
                || (names_a_type && asks_only_to_list(message)) =>
        {
            let topic = message.trim().trim_end_matches(['?', '？']).trim_end();
            Some(RouteDecision::Lookup(topic.to_string()))
        }
        Some(RouteDecision::Lookup(_) | RouteDecision::Clarify { .. })
            if is_only_a_greeting(message) =>
        {
            None
        }
        Some(RouteDecision::Clarify { .. })
            if is_new_work_shaped(message) || asks_what_waits_on_the_user(message) =>
        {
            Some(RouteDecision::Query(message.trim().to_string()))
        }
        other => other,
    }
}

/// Whether `message` asks what is waiting on the user: "waiting on me" or
/// "waiting for my answer", the user's own queue of questions. A request
/// about what waits on someone else ("waiting on Anoop") is not this shape.
///
/// English only.
pub fn asks_what_waits_on_the_user(message: &str) -> bool {
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.windows(3).any(|w| {
        matches!(w[0], "waiting" | "pending" | "outstanding")
            && matches!(w[1], "on" | "for")
            && matches!(w[2], "me" | "my" | "us" | "our")
    })
}

/// Whether every word of `message` is a greeting, a thanks or a word that goes
/// with one ("hi", "thanks, that helps", "good morning"), and at least one is
/// a greeting or a thanks.
///
/// English only, and a closed list. Words that agree to something ("ok",
/// "yes", "sure", "great") are left out: after the assistant offers to do
/// something they are the go-ahead, and are routed as Stage 1 routes them.
pub fn is_only_a_greeting(message: &str) -> bool {
    const GREETING: [&str; 13] = [
        "hi",
        "hello",
        "hey",
        "thanks",
        "thank",
        "thx",
        "ty",
        "cheers",
        "bye",
        "goodbye",
        "morning",
        "afternoon",
        "evening",
    ];
    const WITH_A_GREETING: [&str; 10] = [
        "there", "you", "good", "that", "this", "helps", "helped", "so", "very", "much",
    ];
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().any(|w| GREETING.contains(w))
        && words
            .iter()
            .all(|w| GREETING.contains(w) || WITH_A_GREETING.contains(w))
}

/// The lookup a message is decided to be without asking Stage 1, when the
/// answer is already settled.
///
/// A message Stage 1 is asked about by itself (one with no turns ahead of it,
/// or one shaped like a lookup, and not the answer to a clarifying question)
/// that [`asks_what_the_workspace_holds`] is read as a lookup of the message,
/// whatever query Stage 1 wrote for it: [`decision_on_the_message_alone`]
/// overrides that one answer. What it leaves alone is a clarification and a
/// split, and those are for requests that ask for something to be done. A
/// question that ends in a question mark can ask for one too ("What is the
/// status of the task, and can you mark it done?"), so the skip also needs
/// that no word of the message names a change, which the override does not.
/// So the generation is spent to learn what is already known, and it is the
/// first of the turn's sequential requests.
///
/// A follow-up that leans on its context ("how many of them are open?") is
/// decided the same way Stage 1 decided it before: a lookup of the message,
/// whose search Stage 2 makes with the conversation in view.
///
/// `None` for every other message, which Stage 1 is asked about as before.
pub fn lookup_without_stage1(
    blended_query: &str,
    message: &str,
    answering_a_clarification: bool,
) -> Option<RouteDecision> {
    let asked_alone = !answering_a_clarification
        && (blended_query == message
            || asks_about_the_message_first(blended_query, message, answering_a_clarification));
    if !asked_alone {
        return None;
    }
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if asks_for_a_write(&words) {
        return None;
    }
    match decision_on_the_message_alone(message, false, Some(RouteDecision::Query(String::new()))) {
        decided @ Some(RouteDecision::Lookup(_)) => decided,
        _ => None,
    }
}

/// The decision for a question typed in a chat that pins a skill: a lookup of
/// the message, or `None` when the ordinary route should decide.
///
/// The chat was opened to ask about a node and to change it, and asking comes
/// first (ADR-100). A question there is about that node, so it is read as the
/// options the chat offered are: a lookup, which runs the turn with the pinned
/// skill's read tools and none of its write tools ([`read_only_candidates`]).
/// Left to Stage 1 or to retrieval, "Does this type extend another type?" was
/// ranked behind five skills about other things and offered their write
/// tools.
///
/// Stripping write tools from a request to change something is the costly
/// error, so this under-triggers. The message must open with an English
/// question or retrieval word, which keeps out polite requests ("can you",
/// "could you", "please", "go ahead", "sure") and requests in other languages
/// that only end in a question mark, and no word of it may name a change,
/// inflected or not. Anything else takes the ordinary route.
pub fn decision_for_a_question_in_a_pinned_chat(message: &str) -> Option<RouteDecision> {
    const OPENERS: [&str; 16] = [
        "what", "which", "who", "whose", "how", "why", "when", "where", "does", "is", "are",
        "show", "list", "tell", "describe", "explain",
    ];
    const ALSO_CHANGES: [&str; 5] = ["convert", "drop", "apply", "go", "extended"];
    let message = message.trim();
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if !words.first().is_some_and(|w| OPENERS.contains(w)) || asks_for_a_change(message) {
        return None;
    }
    // Inflected forms: "adding", "added", "removes", "dropped". Stems are cut
    // by characters, so a word in any script is safe.
    let names_a_change = words.iter().any(|w| {
        let mut forms = vec![w.to_string()];
        for suffix in ["s", "es", "d", "ed", "ing"] {
            if let Some(stem) = w.strip_suffix(suffix) {
                forms.push(stem.to_string());
                if suffix == "ing" {
                    forms.push(format!("{stem}e"));
                }
                if suffix == "ing" || suffix == "ed" {
                    let mut chars = stem.chars();
                    if let (Some(last), Some(before)) = (chars.next_back(), chars.next_back()) {
                        if last == before {
                            forms.push(stem.chars().take(stem.chars().count() - 1).collect());
                        }
                    }
                }
            }
        }
        let refs: Vec<&str> = forms.iter().map(String::as_str).collect();
        asks_for_a_write(&refs) || refs.iter().any(|f| ALSO_CHANGES.contains(f))
    });
    if names_a_change {
        return None;
    }
    Some(RouteDecision::Lookup(message.to_string()))
}

/// Whether `message` is one of `options`, as the user would pick or retype
/// it: compared without case, surrounding whitespace or closing punctuation.
pub fn is_offered_option(message: &str, options: &[String]) -> bool {
    fn normalised(text: &str) -> String {
        text.trim()
            .trim_end_matches(['.', '!', '?', '？'])
            .trim_end()
            .to_lowercase()
    }
    let message = normalised(message);
    !message.is_empty() && options.iter().any(|o| normalised(o) == message)
}

/// The decision for a reply that is one of the options a chat's opening
/// message offered, in a chat that pins a skill (ADR-090 §5).
///
/// The chat offered it, so it is not ambiguous and is not put to Stage 1.
/// What it asks for is read off its words, as [`is_lookup_shaped`] and the
/// write verbs read any message: an option that asks to be told something
/// ("Explain this play") is a lookup, which runs the turn without the write
/// tools ([`read_only_candidates`]), and every other option is a query in
/// its own words.
pub fn decision_for_an_offered_option(message: &str) -> RouteDecision {
    let message = message.trim();
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if is_lookup_shaped(message) && !asks_for_a_write(&words) {
        RouteDecision::Lookup(message.to_string())
    } else {
        RouteDecision::Query(message.to_string())
    }
}

/// Whether `message` leans on the message before it: it is one or two words,
/// or it is short and points back with a pronoun, an ordinal or a yes or no.
///
/// "Change it", "the second one", "yes, that", "Tuesday". Read by itself such
/// a message names no subject, and what it asks for is in the assistant's
/// last message. This decides no route. It decides how Stage 1 is shown the
/// turns ahead of the message (`agent_loop`'s `stage1_query_framed`): as the
/// conversation the message replies to, or as background to a request that
/// stands alone.
///
/// English only. A pointing-back word counts in a message of at most
/// [`LEANING_MESSAGE_WORDS`] words: a longer one names its own subject and
/// the word points inside it. Measured on the built-in model, "Also the
/// search indexer, that one's twenty-one days" shown the reply frame was
/// routed as two tasks, the turn before it and its own, on every run. A
/// short request that stands alone and uses one of these words ("send that
/// invoice to Acme") is still shown the reply frame, which asks for the last
/// message to be read into the request only when it does not stand alone.
pub fn leans_on_the_last_message(message: &str) -> bool {
    /// The longest message a pointing-back word makes a reply of.
    const LEANING_MESSAGE_WORDS: usize = 6;
    const POINTING_BACK: [&str; 22] = [
        "it", "its", "that", "this", "these", "those", "them", "one", "ones", "same", "both",
        "first", "second", "third", "last", "yes", "no", "yeah", "yep", "ok", "okay", "sure",
    ];
    let lowered = message.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    !words.is_empty()
        && (words.len() <= 2
            || (words.len() <= LEANING_MESSAGE_WORDS
                && words.iter().any(|w| POINTING_BACK.contains(w))))
}

/// The retrieval query for a lookup: the capability, then the topic.
///
/// A topic alone embeds nearest whichever skill shares a noun with it ("the
/// debounce logic" retrieved Node Deletion and Node Merge). Naming the
/// capability ahead of it is what puts the search skill first, and the
/// wording is the one that skill's description carries.
///
/// It carries the description's opening verbs as well as "search stored
/// knowledge". With that phrase alone, a topic that is a record's name and one
/// of its fields led with the search skill by 0.009 ("Kestrel Gateway sign off
/// date") or lost to Node Deletion by 0.001 ("Kestrel Sync sign off date"),
/// and a lookup that leads with the deletion skill is offered `delete_node`.
/// No wording of the search skill's description closed that without lifting
/// it on requests that are not lookups: naming a date or an owner there put it
/// ahead of Schema Creation on a request to start tracking something. The
/// prefix is on lookups only, and with the verbs those two lead by 0.032 and
/// 0.024; over the lookups measured beside them the smallest lead went from
/// -0.001 to 0.024.
pub fn lookup_retrieval_query(topic: &str) -> String {
    format!("find, look up, or search stored knowledge for {topic}")
}

/// Whether `query` asks for something to be added: it opens with a verb that
/// brings something into being and never asks for a removal.
///
/// An embedding weighs a request's nouns far above its verb, so an add whose
/// record is named after another skill's subject is retrieved as that skill's
/// request. Measured on the locked embedding model, "add cache invalidation
/// decision to architecture decisions" ranked Node Deletion, Play Workflow
/// State, Node Merge and Bulk Import first, and Node Creation sixth:
/// `create_node` was off the surface and `delete_node` was on it. No wording
/// of either description separated the two, the way none separated "remove
/// the resolved tickets" from "mark it resolved".
///
/// The verb is read here instead, off the query Stage 1 wrote, whose tool
/// description asks for the action to be kept. It decides no route. It
/// decides two things about the candidates Stage 2 judges, both in
/// [`retrieve_candidates`]: no skill that removes user data is among them,
/// and one that can create a record is.
///
/// What is added need not be a record: "add a priority field to the ticket
/// type" and "add this note to my reading list" open with one of these verbs
/// too. Neither asks for a removal, so leaving the removing skills out costs
/// them nothing. The second search can cost one a candidate: when it runs, the
/// skill it adds leads, and the one that was third is no longer judged. On
/// the requests of this kind that were measured it does not run, and each
/// keeps its leader.
///
/// English only, and narrow on purpose: "put", "make" and "set" also start
/// requests to change a record, so they are left out, and a request worded
/// with one is routed as it was before this existed.
pub fn is_add_shaped(query: &str) -> bool {
    const ADDING_VERBS: [&str; 9] = [
        "add", "create", "log", "record", "file", "insert", "register", "capture", "jot",
    ];
    let first_word: String = query
        .trim()
        .chars()
        .take_while(|c| c.is_alphabetic())
        .flat_map(char::to_lowercase)
        .collect();
    ADDING_VERBS.contains(&first_word.as_str())
}

/// How many candidates retrieval is asked for on a request to add something.
///
/// Twice [`RETRIEVAL_FETCH`], so that the ranking is still a full one after
/// [`without_destructive_skills`] takes the deletion and merge skills out of
/// it. Asked for [`RETRIEVAL_FETCH`], "add the merge queue decision to our
/// architecture decisions" was left with two skills to judge.
pub const ADD_RETRIEVAL_FETCH: usize = 2 * RETRIEVAL_FETCH;

/// The retrieval query for an add that found no skill able to create a
/// record: the capability, then the request.
///
/// The same shape as [`lookup_retrieval_query`], for the same reason. The
/// wording is the one the creating skill's description carries.
pub fn create_retrieval_query(query: &str) -> String {
    format!("create a new record: {query}")
}

/// Whether a skill can create a record.
pub fn skill_can_create_a_record(candidate: &SkillCandidate) -> bool {
    candidate
        .tools
        .iter()
        .any(|t| Tool::from_name(t) == Some(Tool::CreateNode))
}

/// `ranked` without the skills that can remove user data: the candidates of a
/// request to add something ([`is_add_shaped`]).
///
/// ADR-038 offers a destructive tool only from the skill that won retrieval,
/// and on an add that winner can be a deletion skill matched on a noun. A
/// request that opens with an adding verb is not one to remove anything, so
/// such a skill is not a candidate on it at all: it cannot lead the turn, and
/// the place it held goes to the next skill.
///
/// The skill is left out whole, with the tools it holds that remove nothing.
/// A skill that can both create and remove is therefore not offered on an
/// add, including one a chat pins: a pinned skill that can remove user data
/// needs a retrieval score to clear its bar, and it has none from this query.
pub fn without_destructive_skills(mut ranked: Vec<SkillCandidate>) -> Vec<SkillCandidate> {
    ranked.retain(|c| !skill_is_destructive(c));
    ranked
}

/// Whether none of the candidates Stage 2 would judge can create a record.
///
/// On an add this is the turn that cannot do what was asked: `create_node`
/// is reachable from two skills, and both missed the bound.
///
/// A procedure does not count: it never leads a turn, so the skill that can
/// create a record has to be one that can.
pub fn lacks_a_creating_skill(ranked: &[SkillCandidate]) -> bool {
    !select_candidates(ranked.to_vec())
        .iter()
        .any(can_lead_a_creation)
}

/// Whether a candidate is a tool skill that clears its bar and can create a
/// record.
fn can_lead_a_creation(candidate: &SkillCandidate) -> bool {
    candidate.role != SkillRole::Procedure
        && clears_score_gate(candidate)
        && skill_can_create_a_record(candidate)
}

/// Whether a routing query asks to start keeping a new kind of record: one
/// that opens by setting up or starting to track something, and names a kind
/// of thing and not one record.
///
/// The same defect [`is_add_shaped`] closes for adds, on the other side. The
/// kind's name is all an embedding has to go on, and when it is another
/// skill's subject the request is retrieved as that skill's. Measured on the
/// locked embedding model, "set up Deletion requests with a requester and a
/// due date" ranked Node Deletion first (0.920) and the skill that holds
/// `create_schema` second (0.853); "keep track of merge requests with a
/// reviewer and a status" ranked Node Merge, Graph Editing and Conflict
/// Journal ahead of it, so `create_schema` was not offered at all. About
/// twenty wordings of the descriptions involved were measured and none
/// separated them without a cost on requests about one record.
///
/// So the shape is read off the query Stage 1 wrote. It decides no route. It
/// decides one thing about the candidates Stage 2 judges, in
/// [`retrieve_candidates`]: a skill that can define a type leads them.
///
/// Two openings, each with its own test for a kind of thing:
///
/// - **A tracking phrase** ("keep track of", "start tracking", "begin
///   tracking", "start keeping track of", "track", "log"), followed by a word that
///   can open the name of a kind. That leaves out every word that opens a
///   mention of one thing or of something that is not a record at all
///   ([`OPENS_NO_KIND`]), and a name in the possessive. "Start tracking the
///   login timeout bug", "track an expense", "keep track of my dentist
///   appointment", "track Priya's onboarding", "keep track of when the cycle
///   ends" and "track down the notes on auth" are not this shape.
/// - **"Set up"**, followed by a word that passes the same test, and then
///   the details each one carries, introduced by "with a" or "with an": "set
///   up Postmortems with a severity and a review date". "Set up" also opens
///   requests for one record ("set up a meeting with Priya") and for a view
///   ("set up a board of tickets by status"), which is why it needs both.
///
/// English only, and narrow on purpose. What it misses is routed as it was
/// before this existed: "keep track of the books I lend out" and "start
/// tracking our planning cycles" name a kind behind a word that usually
/// opens one thing. What it takes wrongly is one thing worded with a bare
/// noun: "set up staging with a seed script", "track progress on the Q4
/// cycle".
pub fn is_new_kind_shaped(query: &str) -> bool {
    const TRACKING_PHRASES: [&str; 6] = [
        "start keeping track of ",
        "keep track of ",
        "start tracking ",
        "begin tracking ",
        "track ",
        // "I need a way to log production incidents" reaches Stage 1's query as
        // "log production incidents", which an embedding reads as a journal and
        // ranks the Conflict Journal first (0.822, Schema Creation 0.743).
        "log ",
    ];
    let lowered = query.trim().to_lowercase();
    if let Some(rest) = TRACKING_PHRASES
        .iter()
        .find_map(|phrase| lowered.strip_prefix(phrase))
    {
        return opens_a_kind(rest);
    }
    if let Some(rest) = lowered.strip_prefix("set up ") {
        return opens_a_kind(rest) && (rest.contains(" with a ") || rest.contains(" with an "));
    }
    false
}

/// Words that, right after a tracking phrase or "set up", do not open the
/// name of a kind of record: a determiner, pronoun or possessive that points
/// at one thing, a quantifier that counts single ones, a question word that
/// opens a clause, "down" ("track down" is a lookup), and "in" and "out"
/// ("log in" is signing in).
const OPENS_NO_KIND: [&str; 28] = [
    "a", "an", "the", "this", "that", "these", "those", "it", "them", "my", "our", "your", "his",
    "her", "their", "its", "one", "each", "every", "when", "whether", "what", "who", "how", "why",
    "down", "in", "out",
];

/// Whether `rest`, lowercased, opens with a word that can start the name of a
/// kind: not one of [`OPENS_NO_KIND`], and not a name in the possessive
/// ("priya's onboarding").
fn opens_a_kind(rest: &str) -> bool {
    let word: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    let possessive = word.ends_with("'s") || word.ends_with("\u{2019}s");
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    !word.is_empty() && !possessive && !OPENS_NO_KIND.contains(&word)
}

/// The retrieval query for a new kind of record that did not lead with a
/// skill able to define one: the capability, then the request.
///
/// The same shape as [`create_retrieval_query`]. The wording is the one the
/// type skill's description carries, and of the four measured it is the one
/// that put that skill above every first-search leader.
pub fn new_kind_retrieval_query(query: &str) -> String {
    format!("define a new entity type with custom fields: {query}")
}

/// Whether a skill can define a type.
pub fn skill_can_define_a_type(candidate: &SkillCandidate) -> bool {
    candidate
        .tools
        .iter()
        .any(|t| Tool::from_name(t) == Some(Tool::CreateSchema))
}

/// Whether the candidate that would lead the turn can define a type.
pub fn leads_with_a_type_skill(ranked: &[SkillCandidate]) -> bool {
    leads_with(ranked, skill_can_define_a_type)
}

/// Whether the candidate that would lead the turn `can` do what a request's
/// shape asks for.
fn leads_with(ranked: &[SkillCandidate], can: impl Fn(&SkillCandidate) -> bool) -> bool {
    leading_tool_bearing_candidate(&select_candidates(ranked.to_vec())).is_some_and(can)
}

/// Whether a routing query is a request to answer or reply to a comment: it
/// opens with "answer", "reply" or "respond" and names a comment.
///
/// What follows the record is what the question is about or the answer the
/// user dictated, and those words rank the skills of the record's own
/// subject, which cannot reply to a comment: "answer the question in comments
/// on the hiring plan about whether the two backend roles will open in March
/// if the budget is approved" ranks Commenting on a Node 9th (0.720), with
/// Answering a Question first (0.879). Stage 1 copies dictated words into the
/// query on the locked model, and every wording measured that kept them out
/// broke other Stage-1 routing, so the shape is read here instead.
///
/// English only. "Answer the question Priya asked" with no comment named is
/// not this shape: an open question can be a task or a lookup. What it takes
/// wrongly is a read that opens with one of the verbs: "respond with a
/// summary of the comments on the caching spec" leads with the commenting
/// skill, which can read comments too.
pub fn is_reply_shaped(query: &str) -> bool {
    const REPLYING_VERBS: [&str; 3] = ["answer", "reply", "respond"];
    let lowered = query.trim().to_lowercase();
    let first_word: String = lowered.chars().take_while(|c| c.is_alphabetic()).collect();
    REPLYING_VERBS.contains(&first_word.as_str())
        && lowered
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w == "comment" || w == "comments")
}

/// The retrieval query for a reply that did not lead with a skill able to
/// reply to a comment: the capability, then the request. The same shape as
/// [`create_retrieval_query`].
pub fn reply_retrieval_query(query: &str) -> String {
    format!("reply to a comment on a record: {query}")
}

/// Whether a skill can reply to a comment.
pub fn skill_can_reply_to_a_comment(candidate: &SkillCandidate) -> bool {
    candidate
        .tools
        .iter()
        .any(|t| Tool::from_name(t) == Some(Tool::ReplyToComment))
}

/// Whether a routing query puts a question to a person: it names a question
/// for or to someone ("put down a question for Anoop", "create a question for
/// Anoop"), or it opens with "ask" and a name ("ask Priya to confirm ...").
///
/// What follows is what the question is about and the work that waits on it,
/// and those words rank the skills of that subject instead. Measured on the
/// locked embedding model, with each query as Stage 1 wrote it, "put down a
/// question for Anoop about whether the migration guide covers v1 export
/// format or only v2" scores Answering a Question 0.755 and Deprecating and
/// Migrating 0.894, "ask Anoop about migration guide coverage for v1 export
/// format or just v2 ..." 0.818 against 0.920, and "create a question for
/// Anoop to decide between v1 exports and v2 only ..." 0.835 against Building
/// and Changing a View at 0.878. The procedure lane keeps one procedure, so
/// the tool that creates the question is never offered. Neither a wording of
/// Answering a Question's `use_for` nor a `not_for` on Deprecating and
/// Migrating moved any of the three into the lane.
///
/// The person must be named: the word after "ask", or after "question for"
/// or "question to", reads as a name ([`reads_as_a_name`]). Without that,
/// questions as content took the lane from the procedure their own words
/// ranked: "ask AI to summarise the launch notes" lost Prototyping to
/// Answering a Question, and "add these questions to the interview template"
/// and "convert this question to a task" matched as well.
///
/// English only. A Stage-1 query that lowercases the name, or names the
/// person by a role ("the platform team"), is not this shape. A reply to a
/// comment is not this shape either: [`is_reply_shaped`] reads it first.
pub fn is_question_for_a_person_shaped(query: &str) -> bool {
    if is_reply_shaped(query) {
        return false;
    }
    let words: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let asks_someone = matches!(
        words.as_slice(),
        [ask, name, ..] if ask.eq_ignore_ascii_case("ask") && reads_as_a_name(name)
    );
    let names_a_question_for_someone = words.windows(3).any(|w| {
        let question = w[0].to_lowercase();
        let preposition = w[1].to_lowercase();
        (question == "question" || question == "questions")
            && (preposition == "for" || preposition == "to")
            && reads_as_a_name(w[2])
    });
    asks_someone || names_a_question_for_someone
}

/// Whether `word` reads as a person's name: a capital letter followed by
/// lowercase ones ("Anoop", "Priya"). An acronym ("AI", "Q3"), the pronoun
/// "I" and a lowercase word ("the", "a") do not. A title-cased page, product
/// or day reads as a name too ("copy the questions to Notion", "move the
/// open questions to Roadmap"), and such a request takes the question step:
/// the word alone cannot tell them apart.
fn reads_as_a_name(word: &str) -> bool {
    let mut chars = word.chars();
    chars.next().is_some_and(char::is_uppercase)
        && word.chars().count() > 1
        && chars.all(char::is_lowercase)
}

/// The retrieval query for a question put to a person whose ranking did not
/// put a procedure able to create one in the procedure lane: the capability
/// alone.
///
/// Not the capability and then the request, as [`create_retrieval_query`]
/// is: the lane keeps one procedure per search, and the request's subject
/// still decides which one. Measured on the locked embedding model,
/// "put a question to a person that work waits on: ask Anoop about migration
/// guide coverage for v1 export format or just v2 ..." ranked Deprecating and
/// Migrating 0.928 over Answering a Question 0.926.
pub const QUESTION_RETRIEVAL_QUERY: &str = "put a question to a person that work waits on";

/// Whether a skill can put a question down for a person.
pub fn skill_can_put_a_question(candidate: &SkillCandidate) -> bool {
    candidate
        .tools
        .iter()
        .any(|t| Tool::from_name(t) == Some(Tool::RequestInput))
}

/// Whether a request asks for new work as a whole: a new feature or a new
/// app ("I want to add a new feature", "build a new app for tracking our
/// releases"), which is agreed as a spec before it is built.
///
/// Said that way, the request names no spec, and its other words rank the
/// skills of its subject instead. Measured on the locked model, Stage 1 wrote
/// "add a new feature recurring tasks that repeat every week" for a feature
/// it was told about, and retrieval routed Node Creation, Graph Editing,
/// Schema Creation and Answering a Question; for "I want to build a new app
/// for tracking our releases" it routed Schema Creation first, and both
/// turns created types.
///
/// "New" must follow "a" or "an" and come right before "feature", "app" or
/// "application": "the new feature" is one that exists, and changing it is
/// an issue. A request that names a bug, a fix or something broken, or that
/// adds to something existing or already shipped ("add a new feature to the
/// existing task list: sort by date"), is not this shape: that is one issue.
/// Nor is a feature request or a feature flag, which are records.
///
/// English only.
pub fn is_new_work_shaped(text: &str) -> bool {
    let lowered = text.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.iter().any(|w| {
        matches!(
            *w,
            "bug" | "bugs" | "fix" | "fixes" | "fixing" | "broken" | "existing" | "shipped"
        )
    }) {
        return false;
    }
    words.windows(3).enumerate().any(|(i, w)| {
        matches!(w[0], "a" | "an")
            && w[1] == "new"
            && matches!(w[2], "feature" | "app" | "application")
            && !matches!(
                words.get(i + 3),
                Some(&("request" | "requests" | "flag" | "flags"))
            )
    })
}

/// The retrieval query for a request for new work ([`is_new_work_shaped`]):
/// the capability alone, so the request's subject does not decide which
/// procedure takes the lane.
pub const NEW_WORK_RETRIEVAL_QUERY: &str =
    "write a spec for a new feature or a new app before it is built";

/// Whether the procedure `ranked` puts in the procedure lane, its best one,
/// `can` do what a request's shape asks for.
fn procedure_lane_holds(ranked: &[SkillCandidate], can: impl Fn(&SkillCandidate) -> bool) -> bool {
    ranked
        .iter()
        .filter(|c| c.role == SkillRole::Procedure)
        .max_by(|a, b| a.score.total_cmp(&b.score))
        .is_some_and(can)
}

/// Retrieval's ranking for one routing query, through `retrieve`: a search for
/// a query, asked for a number of candidates.
///
/// A query of none of the shapes below is one search, returned as it came
/// back.
///
/// A request to add something ([`is_add_shaped`]) differs in two ways:
///
/// - It is ranked without the skills that can remove user data
///   ([`without_destructive_skills`]), and asked for
///   [`ADD_RETRIEVAL_FETCH`] so the ranking is still full without them.
/// - When none of the candidates Stage 2 would then judge can create a record,
///   retrieval runs once more on [`create_retrieval_query`], and the best
///   match that can create and cannot remove joins the ranking.
///
/// A request for a new kind of record ([`is_new_kind_shaped`]) differs in one:
/// when the candidate that would lead cannot define a type, retrieval runs
/// once more on [`new_kind_retrieval_query`], and the best match that can
/// joins the ranking. The lead is what is checked, not a place among the
/// candidates, because the fields declared on a write tool come only from the
/// leading candidates ([`declare_write_tool_fields`]) and the leader is the
/// skill the turn is recorded as routed to.
///
/// A request to answer or reply to a comment ([`is_reply_shaped`]) is handled
/// the same way: when the candidate that would lead cannot reply to a comment,
/// retrieval runs once more on [`reply_retrieval_query`], and the best match
/// that can joins the ranking.
///
/// Each way the skill that joins has the score its own search gave it. That
/// score is on the second query's scale, which names the skill's own
/// capability, so the skill usually leads the turn it was added to. Every
/// other candidate keeps the score it had: the second search adds one skill
/// to the ranking and removes none from it, though the skill it adds can take
/// the last place Stage 2 judges.
///
/// A second search that fails leaves the first ranking as it was.
///
/// A request that puts a question to a person
/// ([`is_question_for_a_person_shaped`]) is read after those, whichever of
/// them applied, since "create a question for Anoop" is an add as well: when
/// the procedure lane holds no procedure that can create a question, retrieval
/// runs once more on [`QUESTION_RETRIEVAL_QUERY`], and the best procedure that
/// can takes the lane in place of the procedures the first search ranked. It
/// replaces them rather than joining them because the lane keeps one
/// procedure and the one it displaces was ranked for the question's subject,
/// not for what the request asks. Its score is the one the capability alone
/// gave it, so it does not depend on the request's words. The tool skills
/// are left as they were.
///
/// A request for new work ([`is_new_work_shaped`]) that puts no question to a
/// person is handled the same way, always: retrieval runs once more on
/// [`NEW_WORK_RETRIEVAL_QUERY`], and the best procedure of that search takes
/// the lane. No tool tells the procedure that writes a spec from the others,
/// so the capability's own ranking chooses it; the live retrieval guards hold
/// that it is Writing a Spec.
///
/// `agent_loop`'s `route` and the live retrieval guards both call this, so
/// what the guards measure is the ranking a turn runs on.
pub async fn retrieve_candidates<F, Fut, E>(
    query: &str,
    retrieve: F,
) -> Result<Vec<SkillCandidate>, E>
where
    F: Fn(String, usize) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SkillCandidate>, E>>,
    E: std::fmt::Display,
{
    let ranked = retrieve_for_the_verb(query, &retrieve).await?;
    if is_question_for_a_person_shaped(query) {
        if procedure_lane_holds(&ranked, skill_can_put_a_question) {
            return Ok(ranked);
        }
        let second = retrieve(QUESTION_RETRIEVAL_QUERY.to_string(), ADD_RETRIEVAL_FETCH).await;
        return Ok(with_the_procedure(
            ranked,
            second,
            skill_can_put_a_question,
            query,
        ));
    }
    if is_new_work_shaped(query) {
        let second = retrieve(NEW_WORK_RETRIEVAL_QUERY.to_string(), ADD_RETRIEVAL_FETCH).await;
        return Ok(with_the_procedure(ranked, second, |_| true, query));
    }
    Ok(ranked)
}

/// `ranked` with its procedures replaced by the best procedure of a second
/// search that `can` do what the request's shape asks for, at the score that
/// search gave it. A second search that failed, or held no such procedure
/// above its score bar, leaves `ranked` as it was.
fn with_the_procedure<E: std::fmt::Display>(
    mut ranked: Vec<SkillCandidate>,
    second: Result<Vec<SkillCandidate>, E>,
    can: impl Fn(&SkillCandidate) -> bool,
    query: &str,
) -> Vec<SkillCandidate> {
    match second {
        Ok(second) => {
            let found = second
                .into_iter()
                .find(|c| c.role == SkillRole::Procedure && clears_score_gate(c) && can(c));
            if let Some(found) = found {
                tracing::debug!(
                    skill = %found.name,
                    score = found.score,
                    "the procedure lane lacked a procedure for what the request's shape asks; \
                     put one there"
                );
                ranked.retain(|c| c.role != SkillRole::Procedure);
                ranked.push(found);
                ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
            }
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                query,
                "the second retrieval for a request's shape failed; continuing without it"
            );
        }
    }
    ranked
}

/// [`retrieve_candidates`] for the shapes read from the request's verb: an
/// add, a new kind of record and a reply to a comment.
async fn retrieve_for_the_verb<F, Fut, E>(
    query: &str,
    retrieve: &F,
) -> Result<Vec<SkillCandidate>, E>
where
    F: Fn(String, usize) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SkillCandidate>, E>>,
    E: std::fmt::Display,
{
    // A new kind is read before an add, since "log" opens both: "log production
    // incidents" names a kind and is not one more record. Asked for as many as
    // an add's second search, for the same reason: only one of them is kept, and
    // a workspace's own types can fill the first places of a shorter ranking.
    if is_new_kind_shaped(query) {
        let ranked = retrieve(query.to_string(), RETRIEVAL_FETCH).await?;
        if leads_with(&ranked, skill_can_define_a_type) {
            return Ok(ranked);
        }
        let second = retrieve(new_kind_retrieval_query(query), ADD_RETRIEVAL_FETCH).await;
        return Ok(with_the_best_match(
            ranked,
            second,
            skill_can_define_a_type,
            query,
        ));
    }
    if is_add_shaped(query) {
        let ranked =
            without_destructive_skills(retrieve(query.to_string(), ADD_RETRIEVAL_FETCH).await?);
        if !lacks_a_creating_skill(&ranked) {
            return Ok(ranked);
        }
        // Asked for as many as the first search: only one of them is kept,
        // and a workspace's own types can fill the first places of a shorter
        // ranking.
        let second = retrieve(create_retrieval_query(query), ADD_RETRIEVAL_FETCH)
            .await
            .map(without_destructive_skills);
        return Ok(with_the_best_match(
            ranked,
            second,
            skill_can_create_a_record,
            query,
        ));
    }
    let ranked = retrieve(query.to_string(), RETRIEVAL_FETCH).await?;
    if is_reply_shaped(query) && !leads_with(&ranked, skill_can_reply_to_a_comment) {
        let second = retrieve(reply_retrieval_query(query), ADD_RETRIEVAL_FETCH).await;
        return Ok(with_the_best_match(
            ranked,
            second,
            skill_can_reply_to_a_comment,
            query,
        ));
    }
    Ok(ranked)
}

/// `ranked` with the best match of a second search that `can` do what the
/// request's shape asks for, at the score that search gave it. A skill
/// already ranked is moved, not repeated. A second search that failed, or
/// held no such skill above its score bar, leaves `ranked` as it was.
fn with_the_best_match<E: std::fmt::Display>(
    mut ranked: Vec<SkillCandidate>,
    second: Result<Vec<SkillCandidate>, E>,
    can: impl Fn(&SkillCandidate) -> bool,
    query: &str,
) -> Vec<SkillCandidate> {
    match second {
        Ok(second) => {
            // A procedure never leads a turn, and the skill a shape adds is
            // there to lead it.
            let found = second
                .into_iter()
                .find(|c| c.role != SkillRole::Procedure && clears_score_gate(c) && can(c));
            if let Some(found) = found {
                tracing::debug!(
                    skill = %found.name,
                    score = found.score,
                    "the ranking lacked a skill for what the request's shape asks; added one"
                );
                ranked.retain(|c| c.id != found.id);
                ranked.push(found);
                ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
            }
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                query,
                "the second retrieval for a request's shape failed; continuing without it"
            );
        }
    }
    ranked
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteQueryParams {
    query: String,
    /// The exact name of a listed capability, when the request is plainly
    /// that one. Read apart from the query: see [`named_capability`]. Any
    /// JSON value parses, so a malformed name never costs the query.
    #[serde(default)]
    capability: Option<serde_json::Value>,
}

/// The capability Stage 1 named beside its query, when it named one.
///
/// A query is embedded and ranked against every skill's description, so a
/// request heavy with domain nouns ("done", "checklist", "migration guide")
/// can rank a neighbour that shares the nouns above the procedure whose verb
/// the request is about. The model reads the intent without that noise, so
/// it is asked to name the capability when it is plainly one of the listed
/// ones. The name is only a claim: the caller looks it up in the registry
/// and ignores one that matches no skill.
pub fn named_capability(tool_name: &str, arguments_json: &str) -> Option<String> {
    if tool_name != ROUTE_QUERY_TOOL {
        return None;
    }
    let p: RouteQueryParams = serde_json::from_str(arguments_json).ok()?;
    let name = p.capability?.as_str()?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteClarifyParams {
    question: String,
    #[serde(default)]
    options: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteMultiParams {
    queries: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteLookupParams {
    topic: String,
}

/// The four tools offered at Stage 1, and only these four.
///
/// Offering a fixed, small set makes the model's tool choice a discriminated
/// output: there is no free text to parse, only a tool name and typed
/// arguments. The alternative — asking in prose for a `QUERY:`/`CLARIFY:`
/// prefix — relies on the weakest measured channel and needs a parser whose
/// failures are indistinguishable from model failures.
pub fn stage1_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: ROUTE_QUERY_TOOL.to_string(),
            description:
                "Use when you understand what the user wants. Provide a short search query \
                 describing the capability needed to fulfil it, keeping both the specific nouns \
                 the user named (what kind of thing, what item) AND the action or \
                 distinguishing detail that determines what kind of capability is needed — a \
                 status word, a value, or a verb like update/create/delete/list — rather than \
                 replacing either with a paraphrase or generalizing to a category-level \
                 description. Describe the task using the user's own subject and intent, not a \
                 reinterpreted or flattened one."
                    .to_string(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "A short description of the capability needed, in plain \
                             language, built around the exact noun(s) the user used for the \
                             subject (e.g. keep 'albums', 'venues', 'equipment' — do not \
                             substitute a different word for the same thing, like 'watchlist' \
                             or 'queue' for a category of item the user named directly) AND the \
                             specific action or detail that distinguishes what the user wants \
                             done — e.g. 'update the equipment record worth 2400 to returned', \
                             not just 'equipment items'; do not collapse an update/find-a-\
                             specific-item request into a generic listing description. When \
                             the request puts a question or request down for a person so it \
                             waits for them, name what is created and who it is for: \
                             'create a task for Sam: which vendor signed the contract', not \
                             the subject the question is about."
                    },
                    "capability": {
                        "type": "string",
                        "description": "The exact name of one of the listed capabilities, \
                             only when the request is plainly that capability. Leave it out \
                             when none of them is plainly it."
                    }
                },
                "required": ["query"]
            }),
        },
        // The scoping sentence ("Only when looking it up is the one thing the
        // user wants…") is load-bearing, not tidying. Without it this tool's
        // presence changed two requests that have nothing to do with lookups,
        // measured on the locked model: "set up a way to track X, then
        // separately find what I wrote about Y" stopped being split and kept
        // only its first half, and "help me manage our roadmap" stopped being
        // clarified. Removing the tool restored both; so did this sentence.
        // The same goes for where questions about the agent are pointed: said
        // here, they route as a query; said on route_query instead, they did
        // not. Guarded in `tests/it/live_stage1_golden_prompts.rs`.
        ToolDefinition {
            name: ROUTE_LOOKUP_TOOL.to_string(),
            description:
                "Use when the user asks a question about anything they may have written down or \
                 stored — how something works, what something is, why or when something was \
                 decided, who or where — or asks for something to be found, looked up, or \
                 listed. The answer is looked up in what they have stored, so this is always \
                 clear enough to route: an unfamiliar term is something to search for, never a \
                 reason to ask. Only when looking it up is the one thing the user wants: a \
                 request that also asks for something to be created, changed, or set up is \
                 route_multi, and a request to create, change, or delete something is \
                 route_query. Not for a question about you, the assistant — your skills, your \
                 tools, what you can do: nothing the user stored answers that, so use \
                 route_query with 'describe your own skills'."
                    .to_string(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "topic": {
                        "type": "string",
                        "description": "What to look up, in the user's own words, complete \
                             enough to search on by itself — e.g. 'how invoices get approved'."
                    }
                },
                "required": ["topic"]
            }),
        },
        ToolDefinition {
            name: ROUTE_CLARIFY_TOOL.to_string(),
            description: "Use ONLY when the request is too ambiguous to describe as a capability. \
                 Ask one specific question and offer concrete alternatives — never a bare \
                 'what do you mean?'."
                .to_string(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "One specific question that would resolve the ambiguity."
                    },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Two or more concrete interpretations the user can pick between."
                    }
                },
                "required": ["question"]
            }),
        },
        ToolDefinition {
            name: ROUTE_MULTI_TOOL.to_string(),
            description: "Use when the request contains two or more DISTINCT, UNAMBIGUOUS intents \
                 — the user clearly wants several separate things done, not one thing described at \
                 length. Provide one short query per intent, each built the same way route_query's \
                 query is (keep the subject noun AND the action/detail for that specific intent). \
                 Do NOT use this for a single intent, however it's phrased, and do NOT use this \
                 in place of route_clarify when a single intent is itself ambiguous — those are \
                 different problems."
                .to_string(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "queries": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "One short capability query per distinct intent, in the \
                             order the user mentioned them, each following the same rules as \
                             route_query's query (keep the subject noun and the action/detail). \
                             Two or more entries required — a single intent belongs in route_query \
                             instead."
                    }
                },
                "required": ["queries"]
            }),
        },
    ]
}

/// Recover Stage-1's decision from the model's tool call.
///
/// Returns `None` when the model called neither routing tool or emitted
/// unparseable arguments. The caller treats that as "no routing decision" and
/// falls through to the general tool surface rather than failing the turn:
/// a routing step that cannot decide must not cost the user their request.
pub fn parse_route_decision(tool_name: &str, arguments_json: &str) -> Option<RouteDecision> {
    match tool_name {
        ROUTE_QUERY_TOOL => {
            let p: RouteQueryParams = serde_json::from_str(arguments_json).ok()?;
            let q = p.query.trim();
            if q.is_empty() {
                return None;
            }
            Some(RouteDecision::Query(q.to_string()))
        }
        ROUTE_CLARIFY_TOOL => {
            let p: RouteClarifyParams = serde_json::from_str(arguments_json).ok()?;
            let question = p.question.trim();
            if question.is_empty() {
                return None;
            }
            Some(RouteDecision::Clarify {
                question: question.to_string(),
                options: p.options,
            })
        }
        ROUTE_LOOKUP_TOOL => {
            let p: RouteLookupParams = serde_json::from_str(arguments_json).ok()?;
            let topic = p.topic.trim();
            if topic.is_empty() {
                return None;
            }
            Some(RouteDecision::Lookup(topic.to_string()))
        }
        ROUTE_MULTI_TOOL => {
            let p: RouteMultiParams = serde_json::from_str(arguments_json).ok()?;
            let queries: Vec<String> = p
                .queries
                .iter()
                .map(|q| q.trim().to_string())
                .filter(|q| !q.is_empty())
                .collect();
            // Fewer than two non-empty queries is not a genuine compound
            // intent — either the model over-called this tool for a single
            // intent (fall through to unrouted retrieval on the raw message
            // rather than trust a one-element "multi"), or every entry was
            // blank (no usable decision at all).
            if queries.len() < 2 {
                return None;
            }
            Some(RouteDecision::Multi(queries))
        }
        _ => None,
    }
}

/// The `routing_decision` log tag for a Stage-1 turn that yielded no decision.
///
/// Both outcomes fall through to retrieval on the raw message, but they are
/// different model behaviours: `"none"` means the model called no routing tool
/// (or emitted unparseable route_query/route_clarify arguments), while
/// `"multi_rejected"` means it called `route_multi` without two usable queries
/// (including arguments that would not parse) — splitting a single intent
/// into a "compound" one, the exact over-selection route_multi's guard clauses
/// exist to prevent. Collapsing both into `"none"` would let a routing eval
/// score that failure as a clean single-intent turn.
pub fn undecided_routing_tag<'a>(called_tools: impl IntoIterator<Item = &'a str>) -> &'static str {
    if called_tools.into_iter().any(|t| t == ROUTE_MULTI_TOOL) {
        "multi_rejected"
    } else {
        "none"
    }
}

/// Whether a skill can change graph state, derived from the tools it may fire.
///
/// Blast radius is not a stored property. It is computed from the skill's
/// `tool_whitelist` through the tool registry's own write classification, so
/// it cannot drift from what the skill is actually able to do — adding a
/// mutating tool to a whitelist raises that skill's bar automatically, with
/// no second field to keep in sync.
///
/// An unrecognised tool name counts as mutating. Resolving a name that is not
/// in the registry — a typo, a renamed tool, or a future externally-registered
/// one — yields no write classification at all, and treating that absence as
/// read-only would put the *lower* bar on a skill whose blast radius is
/// unknown. ADR-038 says to bias against the expensive error, so the unknown
/// case belongs on the restrictive side.
///
/// This gates a safety bar, not availability. `stage2_tools` fails open in the
/// other direction on purpose: there, an unknown name simply is not offered,
/// and stranding the model with no tools would be the worse outcome.
pub fn skill_is_mutating(candidate: &SkillCandidate) -> bool {
    candidate
        .tools
        .iter()
        .any(|t| Tool::from_name(t).is_none_or(Tool::is_write))
}

/// Whether a skill can irreversibly remove user data, derived from the tools
/// it may fire.
///
/// Computed from the registry's own classification for the same reason
/// [`skill_is_mutating`] is: adding `delete_node` to a whitelist raises that
/// skill's bar automatically, with no second field to keep in sync.
///
/// Unlike [`skill_is_mutating`], an unrecognised tool name counts as **not**
/// destructive — see [`super::tools::removes_user_data_tool`] for why the
/// unknown case belongs on the opposite side here. In short: an unknown name
/// is already treated as mutating, and treating it as destructive too would
/// apply the strictest bar in the system to any skill with a typo in its
/// whitelist.
pub fn skill_is_destructive(candidate: &SkillCandidate) -> bool {
    candidate
        .tools
        .iter()
        .any(|t| super::tools::removes_user_data_tool(t))
}

/// The retrieval score a candidate must clear to be actionable.
///
/// Scales with blast radius per ADR-038: read-only < mutating < destructive.
/// Checked most-restrictive-first, since a destructive skill is also a
/// mutating one and must not stop at the lower rung.
pub fn score_bar_for(candidate: &SkillCandidate) -> f32 {
    if skill_is_destructive(candidate) {
        DESTRUCTIVE_SKILL_SCORE_BAR
    } else if skill_is_mutating(candidate) {
        MUTATING_SKILL_SCORE_BAR
    } else {
        READ_SKILL_SCORE_BAR
    }
}

/// Whether a candidate clears the **mechanical** half of the Stage-2 gate.
///
/// Passing this is necessary, not sufficient: ADR-038 requires two
/// independently-sourced signals, and the model's judgment supplies the other.
/// A candidate that clears this bar is offered to the model to judge; one that
/// does not is never actionable regardless of what the model says.
///
/// A skill the chat pins clears it without a score (ADR-090 §5). The score
/// stands for evidence that the request is about the skill, and a pin is
/// that evidence already: the chat was created for it.
///
/// Not a destructive skill. A pin says what the chat is for, not that this
/// message asks to remove something, and ADR-038 biases against the
/// expensive error: a pinned skill that can remove user data still has to
/// clear its own bar.
pub fn clears_score_gate(candidate: &SkillCandidate) -> bool {
    (candidate.pinned && !skill_is_destructive(candidate))
        || candidate.score >= score_bar_for(candidate)
}

/// The candidates Stage 2 judges in a chat that pins skills: `selected`, with
/// every pinned skill among them (ADR-090 §5).
///
/// A pinned skill that retrieval also selected is marked, not repeated. One
/// it did not select is added after the others, with the score retrieval gave
/// it (`retrieved_scores`, by skill id) or none. Its score still decides
/// whether it leads the turn, so a request on another topic is led by the
/// skill retrieval found for it.
///
/// With no pinned skill, `selected` is returned as it was.
pub fn with_pinned_skills(
    mut selected: Vec<SkillCandidate>,
    pinned: &[SkillCandidate],
    retrieved_scores: &std::collections::HashMap<String, f32>,
) -> Vec<SkillCandidate> {
    for skill in pinned {
        match selected.iter_mut().find(|c| c.id == skill.id) {
            Some(found) => found.pinned = true,
            None => selected.push(SkillCandidate {
                score: retrieved_scores.get(&skill.id).copied().unwrap_or(0.0),
                pinned: true,
                ..skill.clone()
            }),
        }
    }
    selected
}

/// `candidates` with the pinned skills first, each scored just above the best
/// of the others: the candidates of a reply that picked one of the
/// options a pinned chat's opening message offered (ADR-090 §5).
///
/// Everywhere else a pinned skill leads only when retrieval scored it first,
/// so a request on another topic is led by the skill found for it. An option
/// the chat offered is not another topic: the chat was opened for the pinned
/// skill and the option is its own. Its words are still all retrieval has,
/// and they are generic. Measured on the locked embedding model, "Change a
/// condition" in a play's edit chat ranked Graph Editing (0.938) ahead of
/// Play Authoring (0.870), and the reply asked which play was meant.
///
/// A pinned skill that can remove user data is left where it was: it still
/// has to clear its own bar ([`clears_score_gate`]).
pub fn led_by_pinned_skills(candidates: Vec<SkillCandidate>) -> Vec<SkillCandidate> {
    let leads = |c: &SkillCandidate| c.pinned && !skill_is_destructive(c);
    let (mut pinned, others): (Vec<_>, Vec<_>) = candidates.into_iter().partition(leads);
    let top = others
        .iter()
        .map(|c| c.score)
        .fold(f32::NEG_INFINITY, f32::max);
    // Strictly above, not level: a tie for the lead goes to the last
    // candidate that holds it ([`leading_tool_bearing_candidate`]). Stepped
    // from the last pinned skill to the first, so the first one pinned leads.
    let mut floor = top;
    for skill in pinned.iter_mut().rev() {
        if skill.score <= floor {
            skill.score = floor.next_up();
        }
        floor = skill.score;
    }
    pinned.extend(others);
    pinned
}

/// The highest score among gate-clearing candidates that whitelist at least
/// one tool — "which *tool-bearing* candidate won retrieval". `NEG_INFINITY`
/// when there are none, which every `score >= max` comparison admits, so a
/// tool-less candidate set imposes no ceiling on anyone.
///
/// The invariant this exists to hold: **a candidate that whitelists no tool
/// must not influence which tool-bearing candidate wins.** A candidate with an
/// empty `tools` vec can never contribute a tool name or a descriptor, so it
/// has no stake in who else may — it can only raise the bar that decides them.
///
/// An empty whitelist is the observable property this keys on, and the only
/// one visible at this boundary: `SkillCandidate` carries no notion of
/// candidate kind. Today's producer of such candidates is schema-typed
/// retrieval hits, which describe a schema rather than a capability and carry
/// `tools: []` by construction. One clears the gate unconditionally at the
/// read rung while the lexical backstop pins it at a fixed confidence above
/// any cosine-derived score a real skill can reach — so on every turn where a
/// schema was named outright it took the top score away from a genuinely
/// matching skill. Both consumers below were separately broken by exactly
/// that, which is why the rule is one named thing rather than a coincidence
/// between call sites.
///
/// Computed by explicit max rather than by taking the first candidate: callers
/// do sort by score descending before truncating to `RETRIEVAL_TOP_K`
/// (`agent_loop`'s `route`), but a safety property should not depend on
/// another function's ordering staying that way. Ties keep every candidate at
/// the top score, which both consumers treat alike.
///
/// This narrows the population the max folds over; it does **not** relax the
/// global-max rule either consumer applies with the result.
/// Whether a candidate is in the running to lead the turn: it clears its own
/// blast-radius bar **and** whitelists at least one tool.
///
/// The predicate itself, named once. Both consumers below filter on it, and an
/// earlier revision wrote it out twice — which is the shape this file's own
/// history warns about, since the rule has already drifted between call sites
/// three times. A duplicated `&&` looks too cheap to be worth naming and is
/// exactly what silently diverges.
fn is_tool_bearing_contender(candidate: &SkillCandidate) -> bool {
    clears_score_gate(candidate) && !candidate.tools.is_empty()
}

/// Whether a candidate can lead the turn: a tool-bearing contender that is
/// not a procedure. A procedure scores on requests that belong to a tool
/// skill, and letting it lead would withhold that skill's destructive tool
/// (ADR-038).
fn can_lead(candidate: &SkillCandidate) -> bool {
    is_tool_bearing_contender(candidate) && candidate.role != SkillRole::Procedure
}

fn top_tool_bearing_score<'a>(candidates: impl Iterator<Item = &'a SkillCandidate>) -> f32 {
    candidates
        .filter(|c| can_lead(c))
        .map(|c| c.score)
        .fold(f32::NEG_INFINITY, f32::max)
}

/// The candidate whose whitelist leads the turn — the highest-scoring one that
/// both clears its own bar and actually carries tools.
///
/// The same invariant [`top_tool_bearing_score`] holds, in the shape a caller
/// wants when it needs the candidate itself rather than its score. Both exist
/// because a tool-less candidate has no stake in which tool-bearing candidate
/// wins: a schema-typed retrieval hit carries `tools: []` by construction, and
/// the lexical backstop pins it at a fixed confidence above any cosine-derived
/// score a real skill can reach, so on any turn naming a schema outright it
/// sorts first while contributing nothing to the offered surface.
///
/// Exposed rather than re-derived at each call site: three consumers have now
/// been written against this predicate, and the two that re-derived it were
/// both wrong in the same way before being corrected. A `.find(clears_score_gate)`
/// looks equivalent and is not.
///
/// Takes the max explicitly rather than the first match for the reason
/// [`top_tool_bearing_score`] gives — callers do sort by score descending, but
/// a rule about which candidate leads should not depend on another function's
/// ordering staying that way.
///
/// **Ties differ from [`top_tool_bearing_score`], deliberately.** That function
/// returns a *score*, and its consumers admit every candidate matching it
/// (`c.score >= top_score`), so tied candidates all contribute — see
/// `declare_write_tool_fields_unions_tied_top_scoring_candidates`. This returns
/// *one* candidate, because its consumer records a single name: `DecisionRecord`
/// has no shape for "these two tied". On a tie `max_by` yields the last maximal
/// element, so the answer is stable for a given input order but is not a
/// modelled preference between equals. Do not use this where the union matters;
/// use [`top_tool_bearing_score`] and compare against it.
pub fn leading_tool_bearing_candidate(candidates: &[SkillCandidate]) -> Option<&SkillCandidate> {
    candidates
        .iter()
        .filter(|c| can_lead(c))
        .max_by(|a, b| a.score.total_cmp(&b.score))
}

/// The search the system runs for a lookup that Stage 2 left unsearched, or
/// `None` when this turn's surface does not offer the tool to run it with.
///
/// `search_semantic`, because the topic is in the user's words and that is
/// what it matches on; `search_nodes` matches a keyword against titles and
/// would find nothing for a sentence. Three results come back with their
/// text rather than a snippet, which is what answering a question needs. Long
/// documents are cut off at the tool's own limit.
///
/// Only a tool on the surface is called. The lookup skill is retrieved for
/// every lookup, so the tool is there unless a registry was edited to remove
/// it — and then the turn is left as the model ended it.
pub fn lookup_call(topic: &str, surface: &[ToolDefinition]) -> Option<ToolCallRaw> {
    let tool = Tool::SearchSemantic.name();
    surface.iter().any(|t| t.name == tool).then(|| ToolCallRaw {
        // Unique per call: the id is replayed in the chat's history, and a
        // chat with several lookups must not carry the same one twice.
        id: format!("system_lookup_{}", uuid::Uuid::new_v4().simple()),
        function_name: tool.to_string(),
        arguments_json: serde_json::json!({
            "query": topic,
            "include_markdown": LOOKUP_FULL_RESULTS,
        })
        .to_string(),
        provider_extra: None,
    })
}

/// How many results a system-run lookup returns with their text.
const LOOKUP_FULL_RESULTS: u32 = 3;

/// Render the registry's skill names for the Stage-2 prompt, or `None` when
/// there are none to name.
///
/// A question about the agent's own skills is not a question about the user's
/// knowledge. Skills are system nodes, outside the default search scope, so a
/// search for one finds nothing and the model reports that no such skill
/// exists. The registry is the answer: this states it in the prompt, beside
/// the routed procedures, and says where such a question is answered from.
///
/// It states a fact rather than forbidding the search. "Find the skill for X"
/// reads as a find request, Stage 1 routes it as a lookup, and a lookup is
/// always searched; an instruction never to search would contradict the turn
/// it is shown on. What the model needs there is to know the search result is
/// not where the answer is.
///
/// `names` is the list Stage 1 already carries
/// ([`super::agent_loop::stage1_skill_names`]), so both stages name the same
/// skills, normalised the same way.
pub fn render_skill_names_for_prompt(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    Some(format!(
        "YOUR SKILLS: {}.\nA question about your own skills, or about what you can do, is \
         answered from this list and from any procedure shown below, including when the user \
         asks you to find one. Skills are not stored in the user's notes, so a search does not \
         return them.",
        names.join(", ")
    ))
}

/// Names of the candidates that clear the score gate, comma-separated, for the
/// `routed_skills` log field.
///
/// The same set `render_candidates_for_prompt` writes into Stage 2's prompt and
/// `stage2_tools` scopes the tool surface from, so a log reader can tell which
/// skill a turn was actually routed to rather than only how many candidates
/// retrieval returned.
///
/// A function rather than an inline expression at the log site specifically so
/// the rendered text is testable. The scraper consuming this field parses to
/// end of line — skill names contain spaces and commas, and `tracing` emits the
/// value unquoted — so its exact shape is a contract, and the first version of
/// that scraper silently matched nothing because the shape was assumed rather
/// than asserted.
pub fn routed_skill_names(candidates: &[SkillCandidate]) -> String {
    candidates
        .iter()
        .filter(|c| clears_score_gate(c))
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every retrieved candidate's name and raw score, comma-separated, for the
/// `all_scores` log field — **not** filtered by [`clears_score_gate`], unlike
/// [`routed_skill_names`].
///
/// `routed_skill_names` and the OTel `routing.top_score` attribute together
/// answer "which skill won" and "how well did the winner score", but neither
/// distinguishes a tiebreak (the runner-up scored 0.81 against the winner's
/// 0.82) from a skill that scored badly on its own core use case (0.3, no
/// close competitor) — two defects with different fixes that look identical
/// from the winner's score alone. This is the field that tells them apart
/// from ordinary logs, without a dedicated measurement run.
///
/// Preserves retrieval's score-descending order (the order `route`'s `merged`
/// is already sorted into) rather than re-sorting, so the log line's order
/// matches rank.
pub fn all_candidate_scores(candidates: &[SkillCandidate]) -> String {
    candidates
        .iter()
        .map(|c| format!("{}={:.3}", c.name, c.score))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The candidates a lookup turn can use: those that whitelist no write tool.
///
/// A lookup reads. The procedures of a skill that writes (Node Deletion,
/// Implementing an Issue) ride along when retrieval places them second or third,
/// and with them the schema-writing and node-writing tools they whitelist:
/// thousands of tokens of prompt and tool schema a read cannot use, which a
/// local model pays for as time before its first token. When no candidate is
/// read-only, or none that is clears the score gate, the candidates are
/// returned as retrieved: narrowing must never leave the turn without a
/// procedure.
///
/// The saving is prompt text, not safety: destructive tools were already
/// offered only from the winning candidate. The cost is accepted: a message
/// Stage 1 labels a lookup but that also asks for a change ("find the task and
/// mark it done") runs the turn without the write skills, and the model says
/// it cannot, rather than acting.
///
/// `asked_for_a_change` is whether the user's own message names a change.
/// Stage 1 can read a request to get something done as a lookup, and the
/// narrowing then drops the one procedure retrieval ranked first for it, so
/// the model never sees it. A message that names a change keeps the lane's
/// procedure; the tool skills are still narrowed to those that read. A pinned
/// procedure keeps the rule below and loses its write tools either way.
///
/// A skill the chat pins is kept whatever it whitelists, without its write
/// tools (ADR-090 §5). The chat was opened for it, so a question asked there
/// is answered with its procedure and its read tools, and a turn that only
/// reads cannot write through it: "Explain this play" is offered `get_play`
/// and not `update_play`.
pub fn read_only_candidates(
    candidates: Vec<SkillCandidate>,
    asked_for_a_change: bool,
) -> Vec<SkillCandidate> {
    let read_only: Vec<SkillCandidate> = candidates
        .iter()
        .filter_map(|c| {
            if !c.tools.iter().any(|t| super::tools::is_write_tool(t)) {
                return Some(c.clone());
            }
            if c.pinned {
                let mut reads = c.clone();
                reads.tools.retain(|t| !super::tools::is_write_tool(t));
                return Some(reads);
            }
            (asked_for_a_change && c.role == SkillRole::Procedure).then(|| c.clone())
        })
        .collect();
    if read_only.iter().any(clears_score_gate) {
        read_only
    } else {
        candidates
    }
}

/// Render retrieved candidates for injection into the Stage-2 prompt.
///
/// Delivered **in the prompt** rather than as a tool result. ADR-064 rule 4
/// reserves tool results for resolved facts rather than procedures, and the
/// supporting measurement for skill instructions was taken on prompt-rendered
/// text; the same payload returned as a tool result was observed to suppress
/// tool-calling substantially.
///
/// Only candidates clearing the score gate are rendered — the mechanical gate
/// runs before the judged one, so the model is never asked to judge a
/// candidate the system has already ruled out.
pub fn render_candidates_for_prompt(candidates: &[SkillCandidate]) -> Option<String> {
    let eligible: Vec<&SkillCandidate> =
        candidates.iter().filter(|c| clears_score_gate(c)).collect();
    if eligible.is_empty() {
        return None;
    }

    // Phrased as a direct instruction to act, not to deliberate. An earlier
    // wording ("Pick the ONE that fits and carry out its instructions") framed
    // the turn as a selection exercise, and the model answered it in kind:
    // it narrated which tool it would use — in one case emitting the tool-call
    // JSON inside a code block — instead of calling it. Measured on
    // mistral:7b, that wording produced zero tool calls where the unrouted
    // control produced one.
    //
    // "If none applies" is not a working escape on the locked model. A closing
    // instruction to judge each procedure by what it does and call
    // route_clarify when none fits was measured on gemma-4-e4b against a
    // lexical false-positive top candidate ("mark it resolved" → Conflict
    // Resolution): 0 of 15 clarified, identical to this wording, at every step
    // from the first action through two successful lookups. The model keeps
    // reading rather than noticing no offered tool can write. The fix for that
    // case lives in retrieval (the skill descriptions), not here.
    let mut out = String::from(
        "REFERENCE — procedures relevant to this request. Use whichever applies and IGNORE the \
         rest. Do not describe, quote, or summarise any of it. Your reply must be the tool call \
         itself. If none applies, answer the user normally.\n",
    );
    for (i, c) in eligible.iter().enumerate() {
        out.push_str(&format!("\n--- Candidate {}: {}\n", i + 1, c.name));
        if !c.use_for.is_empty() {
            out.push_str(&format!("Purpose: {}\n", c.use_for));
        }
        if !c.instructions.is_empty() {
            out.push_str(&format!("\n{}\n", c.instructions));
        }
        if let Some(meta) = render_schema_metadata(&c.schema_metadata) {
            // Shared heading with context_ops.rs's resident workspace-context
            // block — see EXISTING_SCHEMAS_HEADER's doc comment. This
            // per-candidate rendering is a second, independent site that
            // shows the same schema metadata; a fix applied only to the
            // resident copy left this one to reinforce the exact
            // contamination the resident copy was changed to guard against.
            out.push_str(&format!("\n{EXISTING_SCHEMAS_HEADER}\n{meta}\n"));
        }
    }
    Some(out)
}

/// Wire names of tools that both require routed guidance (see
/// [`super::tools::Tool::requires_routed_guidance`]) and have that guidance
/// actually available: an eligible candidate whitelists the tool AND a
/// `EXISTING SCHEMAS` block will reach this turn's prompt.
///
/// The block reaches the prompt from **either** of two independent sites, and
/// the tool's required parameter cannot tell them apart — it points at a
/// heading, and one shared constant renders that heading at both:
///
/// - **Per-candidate**: this candidate's own `schema_metadata`, rendered into
///   the Stage-2 candidate block by [`render_candidates_for_prompt`].
/// - **Workspace context**: schemas retrieved semantically for the turn by
///   `context_ops::build_workspace_context`, already resident in the system
///   prompt (`agent_loop`'s `session.dynamic_context`).
///
/// Consulting only the first was a reachability bug rather than a
/// conservative approximation: `resolve_query` is whitelisted by a skill
/// (Graph Editing) that links to no schema, so `skill_ops` falls back
/// to "all non-core schemas" for its `schema_metadata`. In a workspace with
/// no custom schema that fallback is empty, and the tool was withheld from
/// every turn — including turns whose workspace context *did* carry the
/// block. The gate's purpose is to never offer a tool whose required
/// parameter points at something the model cannot see; a block the model can
/// see satisfies that purpose whichever site rendered it.
///
/// Both checks require a type *listed*, not merely a heading: each renderer
/// can emit the heading over nothing — `render_candidates_for_prompt` from
/// its header text alone, and `context_ops`'s from stopping once its
/// character budget is spent. Either would strand the model with a required
/// `node_type` pointing at an empty list.
///
/// **Core types are out of scope by construction.** Every path that fills the
/// block today drops `is_core` schemas (`skill_ops`'s *unscoped* non-core
/// fallback — the branch that applies to `resolve_query`'s unscoped
/// whitelisting skill — and `context_ops::non_core_schema_hits`),
/// so a bare-value update against `task`/`text` renders no block from either
/// source and the tool stays withheld. That matches `resolve_query`'s own
/// description, whose examples are all custom-type (an amount, an invoice, a
/// code); it is a deliberate boundary, not an oversight this function should
/// paper over. See `def_resolve_query` for the one latent path that would
/// widen it.
///
/// `render_disabled: true` (mirrors the caller's `session.routing_disabled`)
/// suppresses only the *candidate* path — that flag exists because injecting
/// the candidate block suppresses tool-calling on some models, which says
/// nothing about the resident workspace block that is present regardless.
pub fn tools_with_available_guidance<'a>(
    candidates: &'a [SkillCandidate],
    render_disabled: bool,
    workspace_context: &str,
) -> std::collections::HashSet<&'a str> {
    // The heading alone is not the guidance — at least one type has to be
    // listed under it. `context_ops`'s renderer emits the heading and then
    // breaks out of its per-schema loop once the character budget is spent,
    // so a budget exhausted by the first line leaves a bare heading behind.
    // Matching on the heading alone would offer the tool while its required
    // `node_type` pointed at an empty list — precisely the strand this gate
    // exists to prevent.
    // Both renderers emit one `- <type_id>...` line per type (see
    // `entity_types_block::EntityTypeDescriptor::render_line`), so the first
    // non-blank line after the heading is the check.
    let workspace_has_block = workspace_context
        .split_once(EXISTING_SCHEMAS_HEADER)
        .and_then(|(_, after)| after.lines().find(|l| !l.trim().is_empty()))
        .is_some_and(|first| first.trim_start().starts_with("- "));
    candidates
        .iter()
        .filter(|c| clears_score_gate(c))
        .filter(|c| {
            // A whitelisting candidate still has to clear the score gate: the
            // workspace block makes the *parameter* answerable, it does not
            // make an unmatched skill's tools eligible.
            workspace_has_block
                || (!render_disabled && render_schema_metadata(&c.schema_metadata).is_some())
        })
        .flat_map(|c| c.tools.iter().map(|t| t.as_str()))
        .collect()
}

/// Render a candidate's `schema_metadata` into the compact form the model
/// already sees elsewhere, or `None` when there is nothing to show.
///
/// Delegates to the shared renderer in `nodespace-core`. This block and the
/// workspace-context one are concatenated into a single system prompt under the
/// same heading, so they must describe a type identically; they previously did
/// not, and the model followed guidance whose referent only one of them
/// emitted. The `schema_metadata` JSON this decodes is produced from the same
/// descriptor type, making the encode/decode one reversible mapping rather than
/// two hand-written projections.
fn render_schema_metadata(meta: &serde_json::Value) -> Option<String> {
    let descriptors = nodespace_core::ops::entity_types_block::descriptors_from_json(meta);
    nodespace_core::ops::entity_types_block::render_entity_types(&descriptors)
}

/// Wire names the eligible candidates permit, with the destructive-tool rule
/// applied. The single source of truth for that rule: [`stage2_tools`] scopes
/// from it and [`destructive_tools_withheld`] reports against it, so the log
/// cannot claim something different from what the model was offered.
fn stage2_permitted_names(candidates: &[SkillCandidate]) -> std::collections::HashSet<&str> {
    // Only a tool-bearing candidate's score decides whose destructive tools
    // are trusted — see [`top_tool_bearing_score`] for the invariant and for
    // what counting tool-less candidates broke here (a genuinely-matching
    // deletion skill silently lost `delete_node` whenever the query named a
    // schema outright: directionally safe but functionally wrong, the tool
    // vanishing for no reason the model or user can see).
    let top_score = top_tool_bearing_score(candidates.iter());

    candidates
        .iter()
        .filter(|c| clears_score_gate(c))
        .flat_map(|c| {
            let is_top = c.score >= top_score;
            c.tools
                .iter()
                .map(|t| t.as_str())
                .filter(move |t| is_top || !super::tools::removes_user_data_tool(t))
        })
        .collect()
}

/// The tools Stage 2 may offer, restricted to what the eligible candidates'
/// whitelists permit: the union of them for ordinary tools, and — for tools
/// that irreversibly remove user data — only the whitelist of the candidate
/// that actually won retrieval. See [`stage2_permitted_names`] for why.
///
/// This is the trust boundary ADR-038 places on the system side: the model
/// judges *among* what retrieval surfaced, and can only fire what the matched
/// skills permit. A skill's `tool_whitelist` was previously read only by
/// external ACP agents; this gives it a local-agent consumer.
///
/// Falls back to the full surface when nothing was retrieved, so an
/// unavailable embedding service degrades to today's behaviour rather than
/// leaving the model with no tools at all — minus any tool whose required
/// parameters depend on the `EXISTING SCHEMAS` block (see
/// [`super::tools::Tool::requires_routed_guidance`] and
/// [`fail_open_surface`]). That exclusion is about *eligibility*, not about
/// the block being absent: workspace context renders it independently of
/// routing, so it may well be present on a fail-open turn. But fail-open
/// means retrieval matched nothing, and ADR-038 puts the trust boundary at
/// what retrieval surfaced. The model still has every other tool to answer
/// the request with.
pub fn stage2_tools(candidates: &[SkillCandidate], all: &[ToolDefinition]) -> Vec<ToolDefinition> {
    stage2_scoped_tools(candidates, all).unwrap_or_else(|| fail_open_surface(all))
}

/// [`stage2_tools`], or `None` where it would fail open to the full surface.
///
/// The turn-end guards need to know which of the two the model ran on: a
/// scoped surface means retrieval chose the capabilities, so a turn that
/// could not finish on it may have been handed the wrong ones.
pub fn stage2_scoped_tools(
    candidates: &[SkillCandidate],
    all: &[ToolDefinition],
) -> Option<Vec<ToolDefinition>> {
    // The union is right for ordinary tools and wrong for destructive ones.
    // A skill contributes its whole whitelist to the surface merely by being
    // one of the (up to three) candidates above its bar — so a weak
    // second/third-place `Node Deletion` put `delete_node` in front of the
    // model on requests that were recording a decision or setting a due date,
    // while contributing nothing the turn actually needed. That is the
    // opposite of ADR-038's "the expensive error is gated hardest": riding
    // along in retrieval cost the destructive skill nothing.
    //
    // So destructive tools are admitted only from the candidate that actually
    // *won* retrieval this turn. A skill that best matches a deletion request
    // still offers `delete_node`; one that merely placed does not.
    //
    // Note this narrows only which candidates may contribute a destructive
    // tool. It is not a second score gate — the winner still had to clear
    // `DESTRUCTIVE_SKILL_SCORE_BAR` to be eligible at all.
    let permitted = stage2_permitted_names(candidates);

    if permitted.is_empty() {
        return None;
    }
    let scoped: Vec<ToolDefinition> = all
        .iter()
        .filter(|t| permitted.contains(t.name.as_str()))
        .cloned()
        .collect();

    // A whitelist naming only tools this build does not register would strand
    // the model with nothing to call. Fail open to the full surface.
    (!scoped.is_empty()).then_some(scoped)
}

/// Most names the whitelist warning lists, and the longest one shown.
const MAX_UNAVAILABLE_SHOWN: usize = 10;
const MAX_UNAVAILABLE_NAME_BYTES: usize = 64;

/// Control characters and the bidirectional formatting characters: neither
/// belongs in a log line.
pub(crate) fn is_unsafe_for_log(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            // soft hyphen and the combining grapheme joiner
            '\u{00AD}' | '\u{034F}'
            // Hangul and Khmer fillers, halfwidth Hangul filler
            | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{3164}' | '\u{FFA0}'
            // line and paragraph separators
            | '\u{2028}' | '\u{2029}'
            // zero-width and invisible formatting: space, non-joiner, joiner,
            // word joiner, invisible operators, BOM
            | '\u{200B}'..='\u{200D}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}'
            // bidirectional controls
            | '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            // deprecated formatting controls
            | '\u{206A}'..='\u{206F}'
            // interlinear annotation and object replacement
            | '\u{FFF9}'..='\u{FFFC}'
            // musical symbol formatting
            | '\u{1D173}'..='\u{1D17A}'
            // the tag block (invisible text) and variation selectors
            | '\u{E0000}'..='\u{E007F}' | '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' | '\u{180B}'..='\u{180F}'
        )
}

/// The warning for a turn whose matched skills whitelist tools that are not on
/// the surface and are not built-in tools: a remote tool (`tool-mcp`,
/// `tool-rest`, `tool-cli` node) that is unknown, disabled, not approved on this
/// device, changed since it was approved, or has no runner or confirmer here.
///
/// A whitelist only NARROWS the surface the gate already offers (`all`); it can
/// never add a tool, so a skill that names a remote tool (including one synced
/// from a peer) brings nothing into reach. This reports the names that therefore
/// match nothing, so the absence is visible. Names only: no description, schema
/// or arguments. `None` when every name resolved. Built-in names are left out
/// (their absence has its own reasons, such as the lookup rules).
pub fn unavailable_whitelist_warning(
    candidates: &[SkillCandidate],
    all: &[ToolDefinition],
) -> Option<String> {
    let offered: std::collections::HashSet<&str> = all.iter().map(|t| t.name.as_str()).collect();
    let names: Vec<&str> = candidates
        .iter()
        .filter(|c| clears_score_gate(c))
        .flat_map(|c| c.tools.iter().map(|t| t.as_str()))
        .filter(|t| !offered.contains(t) && super::tools::Tool::from_name(t).is_none())
        .collect();
    // The names are authored by users and peers: control characters (a newline
    // or an escape sequence would forge or hide log lines) and bidirectional
    // controls (they reorder what a reader sees) are replaced BEFORE the name
    // is cut, and the names are de-duplicated AFTER the cut, so two long names
    // that differ only past the cut are not printed twice.
    let mut names: Vec<String> = names
        .into_iter()
        .map(|n| {
            let mut n: String = n
                .chars()
                .map(|c| if is_unsafe_for_log(c) { '\u{FFFD}' } else { c })
                .collect();
            super::redaction::cut(&mut n, MAX_UNAVAILABLE_NAME_BYTES);
            n
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    if names.is_empty() {
        return None;
    }
    let shown: Vec<&str> = names
        .iter()
        .take(MAX_UNAVAILABLE_SHOWN)
        .map(String::as_str)
        .collect();
    let more = names.len().saturating_sub(MAX_UNAVAILABLE_SHOWN);
    let mut text = format!(
        "a matched skill's tool_whitelist names tools that are not available on this device and are not offered: {}",
        shown.join(", ")
    );
    if more > 0 {
        text.push_str(&format!(", and {more} more"));
    }
    Some(text)
}

/// Add `route_clarify` to a Stage-2 surface when the registry offers it and
/// the surface does not already carry it.
///
/// [`stage2_tools`] scopes to the candidates' whitelists, so a turn whose
/// retrieval surfaced only skills that do not whitelist `route_clarify` had no
/// way to say "none of these fits" — the case where the top candidate won on a
/// shared word rather than on what it does. `route_clarify` performs nothing,
/// so offering it widens no trust boundary; it is ADR-038's Stage-2 clarify
/// branch. The caller decides *whether* to offer it — the clarification
/// contract allows one per intent.
pub fn with_stage2_clarify(
    mut tools: Vec<ToolDefinition>,
    all: &[ToolDefinition],
) -> Vec<ToolDefinition> {
    if tools.iter().any(|t| t.name == ROUTE_CLARIFY_TOOL) {
        return tools;
    }
    if let Some(clarify) = all.iter().find(|t| t.name == ROUTE_CLARIFY_TOOL) {
        tools.push(clarify.clone());
    }
    tools
}

/// Names of destructive tools that a gate-clearing candidate whitelisted but
/// [`stage2_tools`] withheld, because that candidate did not win retrieval.
///
/// Purely for the log line — it re-reads the same rule `stage2_tools` applies
/// rather than reimplementing it, so the two cannot disagree about what was
/// withheld. Empty on the overwhelming majority of turns.
///
/// This exists because the failure it reports is otherwise invisible. When
/// scoping removes the tool a turn needed, the model has no evidence a better
/// tool ever existed: best case it asks the user a confused clarifying
/// question, worst case it reaches for the wrong tool from the narrowed set.
/// Neither the daemon log nor the turn output distinguished that from a model
/// that simply failed to call the tool, so a routing defect read as a model
/// defect.
/// Destructive candidates that retrieval returned but
/// [`DESTRUCTIVE_SKILL_SCORE_BAR`] rejected, as `(name, score)`.
///
/// Distinct from [`destructive_tools_withheld`], which reports a skill that
/// *was* eligible but did not win. This reports one that never became
/// eligible: it would have cleared the mutating bar and been actionable before
/// the destructive rung existed.
///
/// Exists to make a specific, acknowledged risk measurable in the field
/// instead of waiting for a user to report it. Two changes landed together
/// that push the same quantity in opposite directions: the bar a deletion
/// match must clear went **up** to `DESTRUCTIVE_SKILL_SCORE_BAR`, while the
/// `Node Deletion` description was narrowed — and a narrower description
/// embeds *further* from an indirectly-phrased real request ("get rid of that
/// old meeting note"). Both moves are individually justified and the bar is a
/// documented placeholder, but neither was measured against live embeddings,
/// so the band a genuine deletion has to land in is not known.
///
/// A turn appearing here is the signal that the bar is too high: the user
/// asked for something the system read as deletion, and it was dropped
/// entirely rather than offered. Scores logged alongside the names so the
/// distribution can be read off existing logs rather than needing a new eval
/// run to discover it.
pub fn destructive_candidates_below_bar(candidates: &[SkillCandidate]) -> Vec<(&str, f32)> {
    candidates
        .iter()
        .filter(|c| skill_is_destructive(c) && !clears_score_gate(c))
        .map(|c| (c.name.as_str(), c.score))
        .collect()
}

pub fn destructive_tools_withheld(candidates: &[SkillCandidate]) -> Vec<&str> {
    let offered: std::collections::HashSet<&str> = stage2_permitted_names(candidates);
    let mut withheld: Vec<&str> = candidates
        .iter()
        .filter(|c| clears_score_gate(c))
        .flat_map(|c| c.tools.iter().map(|t| t.as_str()))
        .filter(|t| super::tools::removes_user_data_tool(t))
        .filter(|t| !offered.contains(t))
        .collect();
    withheld.sort_unstable();
    withheld.dedup();
    withheld
}

/// Declares `field_values` sub-properties (see
/// [`super::tools::with_declared_field_values`]) on any tool in `tools`
/// shaped for it, sourced from the retrieved-schema data of whichever
/// candidate(s) attain the TURN'S GLOBAL top score among those that cleared
/// the gate — not the top score among only the candidates whitelisting that
/// specific tool. Precise about this because the two read very differently:
/// a tool whitelisted ONLY by a candidate that is not (one of) the turn's
/// overall highest scorer(s) is declared from **no** descriptors and stays
/// on the bare-object fallback, even if that candidate is the sole one
/// offering the tool at all.
///
/// The distractor scenario is why this is the global max rather than a
/// per-tool one: a turn that offers `create_node` alongside `create_schema`
/// specifically so the model can choose wrongly. `create_node` there is
/// whitelisted only by the lower-scoring Node Creation candidate — a
/// per-tool max would find Node Creation as "the top scorer among
/// create_node's own whitelisters" (trivially, being the only one) and
/// declare its fields anyway, making the wrong tool easier to use on
/// exactly the turn that must not reward it. The global-max rule is what
/// actually excludes it: `create_node` only gets declared fields when a
/// candidate whitelisting it ALSO happens to be the turn's overall best
/// match, not merely the best match among candidates that want that
/// specific tool.
///
/// The rule is enforced by `declare_write_tool_fields_leaves_a_lower_scored_candidates_tool_bare`
/// below, which is its only mechanical constraint. `dev-schema-creation.toml`
/// (`packages/agent/goldens/`) shaped the scenario and measures the model
/// never calling `create_node`, but it does NOT exercise this function:
/// the golden runner builds its tool list straight from the TOML and lists
/// routing as out of scope, so it constructs no candidates and asserts
/// nothing here. Treat it as the motivating case, not as a gate that would
/// catch a regression in this code.
///
/// **The known cost of that choice**, caught in review: on a genuinely
/// compound turn — two independently-relevant skills clear the gate for two
/// DIFFERENT, non-competing tools, e.g. a request that both creates a
/// ticket and links it to a sprint — `stage2_tools` legitimately offers
/// both tools (it unions every cleared candidate's whitelist, uncapped by
/// score), but this function will decline to declare fields for whichever
/// tool's candidate is not the turn's single highest scorer, even though
/// that candidate is in no sense a distractor. That turn's lower-priority
/// tool falls back to the pre-existing bare-object-plus-prose shape — not a
/// regression relative to today's production (every write tool is on that
/// shape today), just a missed improvement for that turn. Nothing in the
/// corpus exercises a genuine two-different-tools compound turn, so there is
/// no measured guidance on how to tell it apart mechanically from the
/// distractor case using only candidate score and tool whitelist — doing so
/// well likely needs per-skill retrieval scoping (ranking each tool's
/// candidates independently rather than by one global score) to distinguish
/// "beaten by a better candidate for the same tool" from "a different tool
/// entirely, just scored lower."
/// Pinned by `declare_write_tool_fields_does_not_declare_a_non_top_scoring_but_uncontested_tool`
/// below so this is a documented, deliberate trade-off rather than a latent
/// surprise.
///
/// Ties at the top score are unioned rather than one arbitrarily shadowing
/// the other (see `tools::declared_field_values_properties`) — the fixture
/// this snapshot gate exercises scores its two candidates identically on
/// purpose, and both legitimately whitelist `create_node`.
///
/// Deliberately a separate step from [`stage2_tools`], not folded into it —
/// this injects retrieved-schema CONTENT into the tool surface, the same
/// class of payload `agent_loop.rs`'s `candidate_block` skips injecting into
/// the prompt when `session.routing_disabled`. The routing-reliability
/// matrix (`tests/it/live_openai_compat_routing.rs`) found that injecting that
/// content suppressed tool-calling outright on some served models,
/// independent of the block's content — the finding was about *any*
/// retrieved-schema payload reaching the model, not specifically the
/// prompt-text channel it happened to be measured through. `stage2_tools`'s
/// own tool-list SCOPING (which tools are offered at all) is a different,
/// already-proven-safe mechanism and stays unconditional; this CONTENT step
/// is the caller's responsibility to gate the same way `candidate_block` is,
/// so a model probed unsafe for one retrieved-schema channel is not handed
/// materially the same content through another, unmeasured one.
pub fn declare_write_tool_fields(
    candidates: &[SkillCandidate],
    tools: Vec<ToolDefinition>,
) -> Vec<ToolDefinition> {
    let cleared: Vec<&SkillCandidate> =
        candidates.iter().filter(|c| clears_score_gate(c)).collect();
    // Only a tool-bearing candidate's score decides whose descriptors are
    // declared — see [`top_tool_bearing_score`] for the invariant and for
    // what counting tool-less candidates broke here (every write tool left on
    // the bare-object fallback whenever the query named a schema outright: the
    // schema the user named was exactly what stopped its own fields being
    // declared).
    //
    // The global-max rule this applies the result to stays load-bearing for
    // the distractor case (see the trade-off above and its two pinning tests).
    let max_score = top_tool_bearing_score(cleared.iter().copied());
    tools
        .into_iter()
        .map(|tool| {
            let descriptors: Vec<_> = cleared
                .iter()
                .filter(|c| c.score >= max_score && c.tools.iter().any(|t| t == &tool.name))
                .flat_map(|c| {
                    nodespace_core::ops::entity_types_block::descriptors_from_json(
                        &c.schema_metadata,
                    )
                })
                .collect();
            super::tools::with_declared_field_values(tool, &descriptors)
        })
        .collect()
}

/// The type ids `candidates` carry in their `schema_metadata`, deduplicated
/// in presentation order — several candidates can carry the same type, and a
/// duplicated option is not a wider choice.
///
/// Decoded through `entity_types_block`'s shared descriptor, the one
/// [`render_candidates_for_prompt`] renders from, so a list built here names
/// a type exactly when the block would.
pub fn type_ids<'a>(candidates: impl Iterator<Item = &'a SkillCandidate>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for c in candidates {
        for d in nodespace_core::ops::entity_types_block::descriptors_from_json(&c.schema_metadata)
        {
            if !seen.contains(&d.type_id) {
                seen.push(d.type_id);
            }
        }
    }
    seen
}

/// The types a routed turn is held to, when its matched skills all link to
/// their schemas. `None` when the turn has no such set, which leaves its tool
/// schemas and its dispatch as they are.
///
/// **Whether there is a set** is decided by the candidates that can act: the
/// ones that clear their score bar and whitelist a tool. Every one of them
/// must carry its linked schemas ([`SkillCandidate::schemas_linked`]). A
/// skill that links to none carries retrieval's fallback instead — the type
/// the query names, or the first few custom types — which is a guess at
/// relevance: holding a turn to a guess would refuse a correct call on a type
/// the guess left out. One unlinked candidate is enough to leave the whole
/// turn open, because its tools may act on any type. A candidate that
/// whitelists no tool cannot act, so it cannot leave the turn open.
///
/// **What is in the set** is every type [`render_candidates_for_prompt`]
/// lists: the `schema_metadata` of every candidate that clears its score bar,
/// tool-bearing or not. The enforced set is therefore exactly the set the
/// candidate block shows. A schema-typed retrieval hit is how a custom type
/// the request names outright reaches that block; leaving it out of the set
/// would refuse a call on the one type the user asked for by name. A core
/// type is never a schema hit, so naming `task` does not add it: a held turn
/// offers a core type only when a skill links to it.
///
/// A tool-less candidate that is a skill rather than a schema hit carries the
/// unlinked fallback, and those types join the block and the set alike. That
/// widens the set and refuses nothing the block shows.
///
/// The caller gates this like [`declare_write_tool_fields`]: a turn whose
/// candidate block is withheld was never shown the set.
pub fn offered_types(candidates: &[SkillCandidate]) -> Option<Vec<String>> {
    let mut contenders = candidates
        .iter()
        .filter(|c| is_tool_bearing_contender(c))
        .peekable();
    contenders.peek()?;
    if contenders.any(|c| !c.schemas_linked) {
        return None;
    }

    let offered = type_ids(candidates.iter().filter(|c| clears_score_gate(c)));
    // Linked metadata that decodes to no type would be an `enum` nothing
    // satisfies: every call refused, with no id to name in the refusal.
    (!offered.is_empty()).then_some(offered)
}

/// Put `offered` (see [`offered_types`]) on the existing-type parameter of
/// every tool in `tools` that has one, as an `enum`.
pub fn hold_to_offered_types(
    tools: Vec<ToolDefinition>,
    offered: &[String],
) -> Vec<ToolDefinition> {
    tools
        .into_iter()
        .map(|tool| super::tools::with_offered_types(tool, offered))
        .collect()
}

/// The full tool surface, minus tools whose required parameters depend on the
/// `EXISTING SCHEMAS` block. What [`stage2_tools`] falls back to wherever
/// [`stage2_scoped_tools`] cannot scope, so no fail-open case can drift.
///
/// The exclusion is an *eligibility* judgement, not a claim that the block is
/// absent. Workspace context can render it independently of routing (see
/// [`tools_with_available_guidance`]), so on this path the block may well be
/// in the prompt. But fail-open means retrieval matched nothing: no skill
/// vouched for this turn, and ADR-038 puts the trust boundary at what
/// retrieval surfaced. Handing over a tool whose whole purpose is resolving
/// an ambiguous reference — when the system could not even identify which
/// capability the request needs — widens the surface at exactly the moment
/// there is least reason to trust it. Every other tool remains available.
pub fn fail_open_surface(all: &[ToolDefinition]) -> Vec<ToolDefinition> {
    all.iter()
        .filter(|t| !super::tools::requires_routed_guidance_tool(&t.name))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_named_capability_is_read_from_route_query_only() {
        let named = |tool: &str, args: &str| named_capability(tool, args);
        assert_eq!(
            named(
                ROUTE_QUERY_TOOL,
                r#"{"query":"q","capability":"  Creating an Issue "}"#
            ),
            Some("Creating an Issue".to_string())
        );
        for args in [
            r#"{"query":"q"}"#,
            r#"{"query":"q","capability":null}"#,
            r#"{"query":"q","capability":""}"#,
            r#"{"query":"q","capability":"   "}"#,
            r#"{"query":"q","capability":7}"#,
            r#"{"query":"q","capability":["Creating an Issue"]}"#,
            "not json",
        ] {
            assert_eq!(named(ROUTE_QUERY_TOOL, args), None, "{args}");
        }
        assert_eq!(
            named(
                "route_clarify",
                r#"{"query":"q","capability":"Creating an Issue"}"#
            ),
            None
        );
    }

    #[test]
    fn a_malformed_capability_does_not_cost_the_query() {
        let parsed: RouteQueryParams =
            serde_json::from_str(r#"{"query":"track this bug","capability":7}"#).expect("parses");
        assert_eq!(parsed.query, "track this bug");
    }

    fn candidate(name: &str, score: f32, tools: &[&str]) -> SkillCandidate {
        SkillCandidate {
            id: format!("skill-{name}"),
            name: name.to_string(),
            use_for: format!("{name} description"),
            score,
            tools: tools.iter().map(|t| t.to_string()).collect(),
            instructions: format!("{name} instructions"),
            schema_metadata: json!([]),
            schemas_linked: false,
            role: Default::default(),
            pinned: false,
        }
    }

    /// `c` carrying `types` in its schema metadata, linked or as retrieval's
    /// fallback.
    fn with_types(mut c: SkillCandidate, types: &[&str], linked: bool) -> SkillCandidate {
        c.schema_metadata = json!(types
            .iter()
            .map(|t| json!({"type_id": t, "fields": []}))
            .collect::<Vec<_>>());
        c.schemas_linked = linked;
        c
    }

    fn typed_procedure(name: &str, score: f32, types: &[&str]) -> SkillCandidate {
        let mut p = with_types(
            candidate(name, score, &["search_nodes", "update_node"]),
            types,
            !types.is_empty(),
        );
        p.role = SkillRole::Procedure;
        p
    }

    #[test]
    fn a_procedure_about_other_types_is_not_offered() {
        // The measured case: retrieval ranks the issue procedure first on a
        // request to delete incidents, and the tool skills carry `incident`,
        // the type the message names.
        let names =
            |judged: Vec<SkillCandidate>| judged.into_iter().map(|c| c.name).collect::<Vec<_>>();
        let incident = || vec!["incident".to_string()];
        let tools = || {
            vec![
                with_types(
                    candidate("Node Deletion", 0.904, &["search_nodes", "delete_node"]),
                    &["incident"],
                    false,
                ),
                with_types(
                    candidate("Conflict Journal", 0.853, &["list_conflicts"]),
                    &["incident"],
                    false,
                ),
            ]
        };
        let mut ranked = vec![typed_procedure(
            "Editing an Issue",
            0.925,
            &["issue", "checkbox", "header", "text", "person"],
        )];
        ranked.extend(tools());
        assert_eq!(
            names(select_candidates_naming(ranked.clone(), &incident())),
            ["Node Deletion", "Conflict Journal"]
        );

        // The next procedure that fits takes the lane.
        ranked.push(typed_procedure("Recording a Decision", 0.7, &[]));
        assert_eq!(
            names(select_candidates_naming(ranked, &incident())),
            ["Node Deletion", "Conflict Journal", "Recording a Decision"]
        );

        // A procedure linked to a type in play is offered, and so is any
        // procedure on a turn whose tool skills carry no type.
        let mut issue_turn = vec![typed_procedure(
            "Editing an Issue",
            0.95,
            &["issue", "person"],
        )];
        issue_turn.push(with_types(
            candidate("Graph Editing", 0.85, &["update_node"]),
            &["issue"],
            false,
        ));
        assert_eq!(
            names(select_candidates(issue_turn)),
            ["Graph Editing", "Editing an Issue"]
        );
        // A type the message names counts as in play: the tool skills carry
        // retrieval's guess (`feature-spec`), and the message names `spec`.
        let spec_turn = || {
            vec![
                typed_procedure("Writing a Spec", 0.95, &["spec"]),
                with_types(
                    candidate("Node Creation", 0.85, &["create_node"]),
                    &["feature-spec"],
                    false,
                ),
            ]
        };
        assert_eq!(
            names(select_candidates_naming(spec_turn(), &["spec".to_string()])),
            ["Node Creation", "Writing a Spec"]
        );
        // The type a linked tool skill carries is in play whether or not
        // the message names it.
        assert_eq!(
            names(select_candidates(vec![
                typed_procedure("Writing a Spec", 0.95, &["spec"]),
                with_types(
                    candidate("Node Creation", 0.85, &["create_node"]),
                    &["feature-spec"],
                    true,
                ),
            ])),
            ["Node Creation"]
        );
        // Named by its display name, compared as an id.
        assert_eq!(
            names(select_candidates_naming(
                vec![
                    typed_procedure("Editing an Issue", 0.95, &["feature-spec"]),
                    with_types(
                        candidate("Node Creation", 0.85, &["create_node"]),
                        &["incident"],
                        false,
                    ),
                ],
                &["Feature Spec".to_string()],
            )),
            ["Node Creation", "Editing an Issue"]
        );
        let untyped = vec![
            typed_procedure("Editing an Issue", 0.95, &["issue"]),
            candidate("Graph Editing", 0.85, &["update_node"]),
        ];
        assert_eq!(
            names(select_candidates(untyped)),
            ["Graph Editing", "Editing an Issue"]
        );
    }

    #[test]
    fn the_workspace_types_an_unlinked_skill_guesses_do_not_drop_a_procedure() {
        // The measured case: a workspace that holds `feature-spec` and
        // `planning-cycle`, and a request to file work that names `task` and
        // `query` and neither of those. The tool skills link to no schema,
        // so each carries the workspace's first types.
        let ranked = || {
            vec![
                typed_procedure(
                    "Creating an Issue",
                    0.930,
                    &["issue", "spec", "checkbox", "text", "decision"],
                ),
                with_types(
                    candidate("Graph Editing", 0.909, &["update_node"]),
                    &["feature-spec", "planning-cycle"],
                    false,
                ),
                with_types(
                    candidate("Node Creation", 0.872, &["create_node"]),
                    &["feature-spec", "planning-cycle"],
                    false,
                ),
            ]
        };
        let named = ["task".to_string(), "query".to_string()];
        let judged: Vec<String> = select_candidates_naming(ranked(), &named)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(
            judged,
            ["Graph Editing", "Node Creation", "Creating an Issue"]
        );

        // A procedure below the tool skills is still held to the guess: the
        // measured "organize my design docs" ranked Recording a Decision at
        // 0.787 under Organization at 0.934.
        let organize = vec![
            typed_procedure("Recording a Decision", 0.787, &["decision"]),
            with_types(
                candidate("Organization", 0.934, &["create_node"]),
                &["feature-spec", "planning-cycle"],
                false,
            ),
        ];
        let judged: Vec<String> = select_candidates(organize)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(judged, ["Organization"]);

        // The same guess, named by the message, is a type in play.
        let judged: Vec<String> = select_candidates_naming(ranked(), &["Feature Spec".to_string()])
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(judged, ["Graph Editing", "Node Creation"]);
    }

    #[test]
    fn a_lookup_keeps_the_read_only_candidates_in_their_order() {
        let kept = read_only_candidates(
            vec![
                candidate("Node Deletion", 0.99, &["search_nodes", "delete_node"]),
                candidate("Research & Search", 0.97, &["search_nodes", "get_node"]),
                candidate("Implementing an Issue", 0.96, &["update_task_status"]),
                candidate("Play Workflow State", 0.95, &["get_workflow_state"]),
            ],
            false,
        );
        let names: Vec<&str> = kept.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Research & Search", "Play Workflow State"]);
    }

    #[test]
    fn a_lookup_that_names_a_change_keeps_the_procedure_lane() {
        let retrieved = vec![
            candidate("Research & Search", 0.87, &["search_nodes"]),
            candidate("Graph Editing", 0.83, &["update_node"]),
            procedure(
                "Answering a Question",
                1.07,
                &["run_query", "update_task_status"],
            ),
        ];
        let names = |kept: &[SkillCandidate]| -> Vec<String> {
            kept.iter().map(|c| c.name.clone()).collect()
        };
        assert_eq!(
            names(&read_only_candidates(retrieved.clone(), true)),
            ["Research & Search", "Answering a Question"],
            "the tool skills are narrowed, the procedure the request retrieved stays"
        );
        assert_eq!(
            names(&read_only_candidates(retrieved, false)),
            ["Research & Search"],
            "a lookup that names no change is narrowed as before"
        );
    }

    #[test]
    fn a_pinned_procedure_loses_its_write_tools_on_a_lookup_that_names_a_change() {
        let mut pinned = procedure(
            "Answering a Question",
            0.9,
            &["run_query", "update_task_status"],
        );
        pinned.pinned = true;
        let kept = read_only_candidates(
            vec![
                candidate("Research & Search", 0.8, &["search_nodes"]),
                pinned,
            ],
            true,
        );
        assert_eq!(kept[1].tools, ["run_query"]);
    }

    #[test]
    fn a_procedure_that_clears_the_gate_is_kept_beside_a_read_skill_that_does_not() {
        let retrieved = vec![
            candidate("Node Deletion", 0.99, &["delete_node"]),
            candidate("Research & Search", 0.01, &["search_nodes"]),
            procedure("Answering a Question", 0.9, &["update_task_status"]),
        ];
        let names = |kept: Vec<SkillCandidate>| -> Vec<String> {
            kept.into_iter().map(|c| c.name).collect()
        };
        assert_eq!(
            names(read_only_candidates(retrieved.clone(), true)),
            ["Research & Search", "Answering a Question"],
            "the tool skills that write are left out, with the procedure the message asked for kept"
        );
        assert_eq!(
            names(read_only_candidates(retrieved, false)),
            ["Node Deletion", "Research & Search", "Answering a Question"],
            "with no change named, nothing read-only clears and the retrieved set stands"
        );
    }

    #[test]
    fn a_message_that_asks_for_an_answer_to_be_recorded_names_a_change() {
        for message in [
            "Take the question that's waiting on me and get it answered.",
            "Answer Anoop's question for me",
            "Please answer the question on the migration guide",
            "Mark the review done",
        ] {
            assert!(asks_for_a_change(message), "{message}");
        }
    }

    #[test]
    fn answer_as_a_noun_or_a_read_names_no_change() {
        for message in [
            "Which questions are waiting on me?",
            "What did Anoop answer?",
            "Which questions have been answered?",
            "Show me the answer to the export question",
            "What questions got answered yesterday?",
            "Get all answered questions",
            "Get the answered questions",
        ] {
            assert!(!asks_for_a_change(message), "{message}");
        }
    }

    #[test]
    fn a_lookup_with_no_read_only_candidate_keeps_what_was_retrieved() {
        let retrieved = vec![
            candidate("Node Deletion", 0.99, &["delete_node"]),
            candidate("Organization", 0.97, &["create_relationship"]),
        ];
        let kept = read_only_candidates(retrieved.clone(), false);
        assert_eq!(kept.len(), retrieved.len());
    }

    #[test]
    fn a_read_only_candidate_below_the_score_gate_does_not_replace_the_retrieved_set() {
        let retrieved = vec![
            candidate("Node Deletion", 0.99, &["delete_node"]),
            candidate("Research & Search", 0.01, &["search_nodes"]),
        ];
        assert!(!clears_score_gate(&retrieved[1]));
        let kept = read_only_candidates(retrieved, false);
        assert_eq!(
            kept.len(),
            2,
            "narrowing must not leave a procedure the gate rejects"
        );
    }

    #[test]
    fn a_query_that_opens_with_an_adding_verb_is_add_shaped() {
        for query in [
            "add cache invalidation decision to architecture decisions",
            "Add the cache invalidation decision to our architecture decisions.",
            "  create a task for the removal of the legacy auth module",
            "log a bug about the merge conflict in the sync engine",
            "record the decision to drop the v1 API",
            "file a bug: the conflict journal shows stale entries",
        ] {
            assert!(is_add_shaped(query), "{query:?}");
        }
    }

    #[test]
    fn a_query_that_removes_changes_or_looks_up_is_not_add_shaped() {
        for query in [
            "delete the cache invalidation decision",
            "remove all the resolved incidents",
            "get rid of that old meeting note",
            "merge the two Sarah Chen records",
            "mark the incident as resolved",
            "put the login timeout bug on the release blockers list",
            "make the launch task high priority",
            "start tracking planning cycles",
            "search stored knowledge for the merge gate",
            // The verb has to be the whole first word.
            "address the review comments",
            "logging is too noisy",
            "",
        ] {
            assert!(!is_add_shaped(query), "{query:?}");
        }
    }

    /// A retrieval double: the rankings to return, by query, and a record of
    /// every search asked for.
    struct Searches {
        rankings: Vec<(String, Vec<SkillCandidate>)>,
        asked: std::sync::Mutex<Vec<(String, usize)>>,
    }

    impl Searches {
        fn new(rankings: Vec<(&str, Vec<SkillCandidate>)>) -> Self {
            Self {
                rankings: rankings
                    .into_iter()
                    .map(|(q, r)| (q.to_string(), r))
                    .collect(),
                asked: std::sync::Mutex::new(Vec::new()),
            }
        }

        async fn run(&self, query: &str) -> Result<Vec<SkillCandidate>, String> {
            retrieve_candidates(query, |q, limit| async move {
                self.asked.lock().unwrap().push((q.clone(), limit));
                let ranking = self
                    .rankings
                    .iter()
                    .find(|(known, _)| *known == q)
                    .map(|(_, r)| r.clone())
                    .ok_or_else(|| format!("no ranking for {q:?}"))?;
                Ok(ranking.into_iter().take(limit).collect())
            })
            .await
        }

        fn asked(&self) -> Vec<(String, usize)> {
            self.asked.lock().unwrap().clone()
        }
    }

    const ADD: &str = "add cache invalidation decision to architecture decisions";

    /// The ranking measured for [`ADD`] on the locked embedding model.
    fn collision_ranking() -> Vec<SkillCandidate> {
        vec![
            candidate("Node Deletion", 0.816, &["delete_node", "search_nodes"]),
            candidate("Play Workflow State", 0.801, &["get_workflow_state"]),
            candidate("Node Merge", 0.787, &["merge_conflict", "get_conflict"]),
            candidate("Bulk Import", 0.768, &["create_nodes_from_markdown"]),
            candidate(
                "Conflict Journal",
                0.767,
                &["list_conflicts", "dismiss_conflict"],
            ),
            candidate("Node Creation", 0.763, &["create_node", "update_node"]),
        ]
    }

    #[tokio::test]
    async fn a_query_that_is_not_an_add_is_one_search_returned_as_it_came() {
        let query = "delete the cache invalidation decision";
        let searches = Searches::new(vec![(query, collision_ranking())]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(
            names(&ranked),
            [
                "Node Deletion",
                "Play Workflow State",
                "Node Merge",
                "Bulk Import"
            ],
            "a removal keeps the skill that removes, in the lead"
        );
        assert_eq!(searches.asked(), [(query.to_string(), RETRIEVAL_FETCH)]);
    }

    #[tokio::test]
    async fn an_add_is_ranked_without_the_skills_that_remove_user_data() {
        let searches = Searches::new(vec![(ADD, collision_ranking())]);
        let ranked = searches.run(ADD).await.unwrap();
        assert!(
            !ranked.iter().any(skill_is_destructive),
            "ranked: {:?}",
            names(&ranked)
        );
        assert!(
            !stage2_permitted_names(&select_candidates(ranked)).contains("delete_node"),
            "delete_node must not be offered on an add"
        );
    }

    #[tokio::test]
    async fn an_add_asks_for_enough_to_fill_the_ranking_without_them() {
        // Node Creation is sixth: asked for RETRIEVAL_FETCH it is never
        // returned, and the two skills dropped leave two to judge.
        let searches = Searches::new(vec![(ADD, collision_ranking())]);
        let ranked = searches.run(ADD).await.unwrap();
        assert_eq!(searches.asked()[0], (ADD.to_string(), ADD_RETRIEVAL_FETCH));
        assert_eq!(
            names(&ranked),
            [
                "Play Workflow State",
                "Bulk Import",
                "Conflict Journal",
                "Node Creation"
            ]
        );
    }

    #[tokio::test]
    async fn an_add_with_no_creating_skill_among_the_judged_gets_one_from_a_second_search() {
        let second = create_retrieval_query(ADD);
        let searches = Searches::new(vec![
            (ADD, collision_ranking()),
            (
                &second,
                vec![
                    candidate("Schema Creation", 0.921, &["create_schema"]),
                    candidate("Node Creation", 0.908, &["create_node", "update_node"]),
                    candidate("Graph Editing", 0.881, &["update_node", "create_node"]),
                ],
            ),
        ]);
        let judged = select_candidates(searches.run(ADD).await.unwrap());

        // The best match that can create, not the best match: Schema Creation
        // leads the second search and holds no create_node.
        assert_eq!(judged[0].name, "Node Creation");
        assert_eq!(
            judged[0].score, 0.908,
            "it keeps the score its search gave it"
        );
        assert_eq!(
            judged.iter().filter(|c| c.name == "Node Creation").count(),
            1,
            "a skill already ranked below the bound is moved, not repeated"
        );
        // Everyone else keeps their score, and nobody new arrives with it.
        // Four are judged: Play Workflow State is a read-only skill that no
        // longer leads, so the next one that can write is kept too.
        assert_eq!(
            names(&judged),
            [
                "Node Creation",
                "Play Workflow State",
                "Bulk Import",
                "Conflict Journal"
            ]
        );
        assert_eq!(judged[1].score, 0.801);
        assert!(stage2_permitted_names(&judged).contains("create_node"));
        assert_eq!(
            searches.asked(),
            [
                (ADD.to_string(), ADD_RETRIEVAL_FETCH),
                (second, ADD_RETRIEVAL_FETCH)
            ]
        );
    }

    #[tokio::test]
    async fn the_second_search_does_not_bring_back_a_skill_that_removes() {
        // A skill that can create and delete leads the second search. It was
        // dropped from the first ranking, and must not return through the
        // second with a score that leads the turn.
        let second = create_retrieval_query(ADD);
        let searches = Searches::new(vec![
            (ADD, collision_ranking()),
            (
                &second,
                vec![
                    candidate("Housekeeping", 0.95, &["create_node", "delete_node"]),
                    candidate("Node Creation", 0.908, &["create_node"]),
                ],
            ),
        ]);
        let judged = select_candidates(searches.run(ADD).await.unwrap());
        assert_eq!(judged[0].name, "Node Creation");
        assert!(
            !judged.iter().any(skill_is_destructive),
            "judged: {:?}",
            names(&judged)
        );
        assert!(!stage2_permitted_names(&judged).contains("delete_node"));
    }

    /// The cost of ranking the added skill on the second query's scale, in a
    /// compound request: it can outrank the deletion skill the other half
    /// retrieved, and a removing tool is offered only from the leader.
    #[tokio::test]
    async fn in_a_compound_request_the_added_skill_can_outrank_the_other_halfs_deletion() {
        let removal = "delete the old draft";
        let second = create_retrieval_query(ADD);
        let searches = Searches::new(vec![
            (ADD, collision_ranking()),
            (
                &second,
                vec![candidate("Node Creation", 0.908, &["create_node"])],
            ),
            (
                removal,
                vec![candidate("Node Deletion", 0.86, &["delete_node"])],
            ),
        ]);
        // The merge `agent_loop`'s `route` makes of a compound request's
        // queries: every ranking, deduplicated, by score.
        let mut merged = searches.run(ADD).await.unwrap();
        merged.extend(searches.run(removal).await.unwrap());
        merged.sort_by(|a, b| b.score.total_cmp(&a.score));
        let judged = select_candidates(merged);

        assert_eq!(names(&judged)[..2], ["Node Creation", "Node Deletion"]);
        let offered = stage2_permitted_names(&judged);
        assert!(offered.contains("create_node"));
        assert!(
            !offered.contains("delete_node"),
            "the deletion skill is a candidate and does not lead, so its tool is withheld"
        );
        assert_eq!(destructive_tools_withheld(&judged), ["delete_node"]);
    }

    #[tokio::test]
    async fn an_add_that_already_reaches_a_creating_skill_is_not_searched_twice() {
        let query = "add a spec for the CSV import pipeline";
        let searches = Searches::new(vec![(
            query,
            vec![
                candidate("Bulk Import", 0.875, &["create_nodes_from_markdown"]),
                candidate("Node Creation", 0.791, &["create_node"]),
                candidate("Schema Creation", 0.780, &["create_schema"]),
            ],
        )]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(
            names(&ranked),
            ["Bulk Import", "Node Creation", "Schema Creation"]
        );
        assert_eq!(searches.asked().len(), 1);
    }

    #[tokio::test]
    async fn a_second_search_that_fails_leaves_the_first_ranking() {
        // No ranking is registered for the second query, so that search errs.
        let searches = Searches::new(vec![(ADD, collision_ranking())]);
        let ranked = searches.run(ADD).await.unwrap();
        assert_eq!(searches.asked().len(), 2);
        assert_eq!(
            names(&ranked),
            [
                "Play Workflow State",
                "Bulk Import",
                "Conflict Journal",
                "Node Creation"
            ]
        );
    }

    #[tokio::test]
    async fn a_first_search_that_fails_is_the_callers_error() {
        let searches = Searches::new(vec![]);
        assert!(searches.run(ADD).await.is_err());
    }

    #[test]
    fn a_query_that_sets_up_or_starts_tracking_a_kind_of_thing_is_new_kind_shaped() {
        for query in [
            "set up Postmortems with a severity and review date",
            "Set up Runbooks with a service and a last reviewed date.",
            "set up Retrospectives with an owner and a follow-up date",
            "keep track of incident postmortems with severity and review date",
            "keep track of decisions behind each feature",
            "start tracking planning cycles",
            "begin tracking design decisions",
            "  start keeping track of production incidents",
            "track planning cycles",
            "log production incidents",
        ] {
            assert!(is_new_kind_shaped(query), "{query:?}");
        }
    }

    #[test]
    fn a_query_about_one_record_or_a_view_is_not_new_kind_shaped() {
        for query in [
            // A tracking phrase, then a word that points at one thing.
            "start tracking the login timeout bug",
            "track this task's progress",
            "start tracking the offline sync spec's sign-off",
            "keep track of the Q4 cycle's status",
            "keep track of it",
            "track an expense",
            "start tracking a bug in the importer",
            // A possessive, a quantifier, a clause, and a lookup idiom.
            "keep track of my dentist appointment on Friday",
            "start tracking our planning cycles",
            "start tracking Priya's onboarding",
            "track Acme\u{2019}s renewal",
            "track one expense",
            "log an expense",
            "log the outage from this morning",
            "log in to the dashboard",
            "log out of the app",
            "track each open ticket",
            "keep track of when the Q4 cycle ends",
            "track whether the deploy finished",
            "keep track of what we decided about caching",
            "start keeping track of who owes me money",
            "track down the notes on the auth redesign",
            // "Set up" with an article, or with no details named.
            "set up a meeting with Priya on Friday",
            "set up a board of tickets by status",
            "set up the staging database with a seed script",
            "set up Postmortems",
            "set up our retro with an agenda",
            // The phrase has to open the query, whole.
            "we should start tracking production incidents",
            "tracking is broken on the dashboard",
            "tracker for the venues I book",
            "add a task to keep track of renewals",
            "track",
            "",
        ] {
            assert!(!is_new_kind_shaped(query), "{query:?}");
        }
    }

    const NEW_KIND: &str = "set up Deletion requests with a requester and a due date";

    /// The ranking measured for [`NEW_KIND`] on the locked embedding model.
    fn new_kind_collision_ranking() -> Vec<SkillCandidate> {
        vec![
            candidate("Node Deletion", 0.920, &["delete_node", "search_nodes"]),
            candidate("Schema Creation", 0.853, &["create_schema"]),
            candidate("Node Creation", 0.831, &["create_node", "update_node"]),
            candidate("Play Authoring", 0.814, &["update_play"]),
        ]
    }

    #[tokio::test]
    async fn a_new_kind_another_skill_leads_gets_a_type_skill_from_a_second_search() {
        let second = new_kind_retrieval_query(NEW_KIND);
        let searches = Searches::new(vec![
            (NEW_KIND, new_kind_collision_ranking()),
            (
                &second,
                vec![
                    candidate("Schema Creation", 0.993, &["create_schema"]),
                    candidate("Node Creation", 0.914, &["create_node", "update_node"]),
                ],
            ),
        ]);
        let judged = select_candidates(searches.run(NEW_KIND).await.unwrap());

        assert_eq!(
            names(&judged),
            ["Schema Creation", "Node Deletion", "Node Creation"],
            "the type skill is moved to the lead, not repeated"
        );
        assert_eq!(
            judged[0].score, 0.993,
            "it has the score its search gave it"
        );
        assert_eq!(judged[2].score, 0.831, "and nobody else's score moved");
        let offered = stage2_permitted_names(&judged);
        assert!(offered.contains("create_schema"));
        assert!(
            !offered.contains("delete_node"),
            "the deletion skill no longer leads, so its tool is withheld"
        );
        assert_eq!(
            searches.asked(),
            [
                (NEW_KIND.to_string(), RETRIEVAL_FETCH),
                (second, ADD_RETRIEVAL_FETCH)
            ]
        );
    }

    #[tokio::test]
    async fn a_new_kind_a_type_skill_already_leads_is_not_searched_twice() {
        let query = "start tracking planning cycles";
        let searches = Searches::new(vec![(
            query,
            vec![
                candidate("Schema Creation", 0.872, &["create_schema"]),
                candidate("Graph Editing", 0.828, &["update_node", "create_node"]),
            ],
        )]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(names(&ranked), ["Schema Creation", "Graph Editing"]);
        assert_eq!(searches.asked().len(), 1);
    }

    #[tokio::test]
    async fn a_type_skill_that_places_without_leading_is_searched_for_again() {
        // Third place offers `create_schema`, and still leaves the turn routed
        // to the record skill with that skill's fields on the write tools.
        let query = "keep track of merge requests with a reviewer and a status";
        let second = new_kind_retrieval_query(query);
        let searches = Searches::new(vec![
            (
                query,
                vec![
                    candidate("Graph Editing", 0.906, &["update_node", "create_node"]),
                    candidate("Conflict Journal", 0.879, &["list_conflicts"]),
                    candidate("Schema Creation", 0.866, &["create_schema"]),
                ],
            ),
            (
                &second,
                vec![candidate("Schema Creation", 1.007, &["create_schema"])],
            ),
        ]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(
            names(&ranked),
            ["Schema Creation", "Graph Editing", "Conflict Journal"]
        );
    }

    #[tokio::test]
    async fn a_log_of_a_kind_is_read_as_a_new_kind_before_it_is_read_as_an_add() {
        // "log" opens an add and a new kind. "log production incidents" is
        // Stage 1's wording of "I need a way to log production incidents", and
        // ranked the Conflict Journal first (0.822) and Schema Creation fourth
        // (0.743): read as an add, the second search asked for a skill that
        // creates a record, and a type skill was never searched for.
        let query = "log production incidents";
        let second = new_kind_retrieval_query(query);
        let searches = Searches::new(vec![
            (
                query,
                vec![
                    candidate("Conflict Journal", 0.822, &["list_conflicts"]),
                    candidate("Node Creation", 0.781, &["create_node"]),
                    candidate("Schema Creation", 0.743, &["create_schema"]),
                ],
            ),
            (
                &second,
                vec![candidate("Schema Creation", 0.95, &["create_schema"])],
            ),
        ]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(ranked[0].name, "Schema Creation");
        let asked: Vec<String> = searches.asked().into_iter().map(|(q, _)| q).collect();
        assert_eq!(asked, [query.to_string(), second]);
    }

    #[tokio::test]
    async fn a_log_of_one_record_is_still_an_add() {
        let query = "log an expense";
        let create = create_retrieval_query(query);
        let searches = Searches::new(vec![
            (
                query,
                vec![candidate("Conflict Journal", 0.8, &["list_conflicts"])],
            ),
            (
                &create,
                vec![candidate("Node Creation", 0.9, &["create_node"])],
            ),
        ]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(ranked[0].name, "Node Creation");
        let asked: Vec<String> = searches.asked().into_iter().map(|(q, _)| q).collect();
        assert_eq!(asked, [query.to_string(), create]);
    }

    #[tokio::test]
    async fn a_new_kind_whose_second_search_fails_or_finds_no_type_skill_keeps_its_ranking() {
        // No ranking is registered for the second query, so that search errs.
        let failing = Searches::new(vec![(NEW_KIND, new_kind_collision_ranking())]);
        let ranked = failing.run(NEW_KIND).await.unwrap();
        assert_eq!(failing.asked().len(), 2);
        assert_eq!(ranked[0].name, "Node Deletion");

        let second = new_kind_retrieval_query(NEW_KIND);
        let without = Searches::new(vec![
            (NEW_KIND, new_kind_collision_ranking()),
            (
                &second,
                vec![
                    candidate("Node Creation", 0.95, &["create_node"]),
                    // Below the mutating bar: not a skill the turn may use.
                    candidate("Schema Creation", 0.2, &["create_schema"]),
                ],
            ),
        ]);
        let ranked = without.run(NEW_KIND).await.unwrap();
        assert_eq!(
            names(&ranked),
            [
                "Node Deletion",
                "Schema Creation",
                "Node Creation",
                "Play Authoring"
            ]
        );
        assert_eq!(ranked[1].score, 0.853);
    }

    #[tokio::test]
    async fn a_request_about_one_record_that_opens_like_a_new_kind_is_one_search() {
        let query = "keep track of the Q4 cycle's status";
        let searches = Searches::new(vec![(
            query,
            vec![
                candidate("Graph Editing", 0.870, &["update_node", "create_node"]),
                candidate("Schema Creation", 0.784, &["create_schema"]),
            ],
        )]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(names(&ranked), ["Graph Editing", "Schema Creation"]);
        assert_eq!(searches.asked().len(), 1);
    }

    #[test]
    fn an_answer_or_reply_that_names_a_comment_is_reply_shaped() {
        for query in [
            "answer the question in comments on the hiring plan about whether the two \
             backend roles will open in March if the budget is approved",
            "Reply to Dana's comment on the rollout plan",
            "respond to the comments on the sync decision",
            "answer the question in the comments on our decision that a GraphQL API won't be built",
        ] {
            assert!(is_reply_shaped(query), "{query:?}");
        }
    }

    #[test]
    fn a_reply_with_no_comment_or_a_comment_with_no_reply_is_not_reply_shaped() {
        for query in [
            // An open question can be a task or a lookup.
            "answer the question Priya asked",
            "reply to the vendor email",
            // Adding a comment is an add.
            "add a comment to the caching spec",
            // The verb must open the query, and "comments" must be a word.
            "what did people say in the comments on the sync decision?",
            "answer the commentary request",
        ] {
            assert!(!is_reply_shaped(query), "{query:?}");
        }
    }

    #[test]
    fn a_read_that_opens_with_a_replying_verb_is_reply_shaped() {
        // Taken wrongly, and documented on `is_reply_shaped`.
        assert!(is_reply_shaped(
            "respond with a summary of the comments on the caching spec"
        ));
    }

    const REPLY: &str =
        "answer the question in comments on the hiring plan about whether the two backend \
         roles will open in March if the budget is approved";

    /// The ranking measured for [`REPLY`] on the locked embedding model, top four.
    fn reply_ranking() -> Vec<SkillCandidate> {
        vec![
            candidate("Answering a Question", 0.879, &["search_nodes"]),
            candidate("Play Workflow State", 0.801, &["update_node"]),
            candidate("Schema Creation", 0.786, &["create_schema"]),
            candidate("Graph Editing", 0.760, &["update_node", "create_node"]),
        ]
    }

    #[tokio::test]
    async fn a_reply_another_skill_leads_gets_a_commenting_skill_from_a_second_search() {
        let second = reply_retrieval_query(REPLY);
        let searches = Searches::new(vec![
            (REPLY, reply_ranking()),
            (
                &second,
                vec![
                    candidate(
                        "Commenting on a Node",
                        0.95,
                        &["add_comment", "reply_to_comment"],
                    ),
                    candidate("Graph Editing", 0.81, &["update_node"]),
                ],
            ),
        ]);
        let judged = select_candidates(searches.run(REPLY).await.unwrap());
        let leader = leading_tool_bearing_candidate(&judged).map(|c| c.name.as_str());
        assert_eq!(leader, Some("Commenting on a Node"));
        assert!(stage2_permitted_names(&judged).contains("reply_to_comment"));
        assert_eq!(
            searches.asked(),
            [
                (REPLY.to_string(), RETRIEVAL_FETCH),
                (second, ADD_RETRIEVAL_FETCH)
            ]
        );
    }

    #[tokio::test]
    async fn a_reply_a_commenting_skill_already_leads_is_not_searched_twice() {
        let query = "reply to Dana's comment on the rollout plan";
        let searches = Searches::new(vec![(
            query,
            vec![
                candidate("Commenting on a Node", 0.88, &["reply_to_comment"]),
                candidate("Graph Editing", 0.80, &["update_node"]),
            ],
        )]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(names(&ranked), ["Commenting on a Node", "Graph Editing"]);
        assert_eq!(searches.asked().len(), 1);
    }

    #[tokio::test]
    async fn a_reply_whose_second_search_fails_keeps_its_ranking() {
        // No ranking is registered for the second query, so that search errs.
        let failing = Searches::new(vec![(REPLY, reply_ranking())]);
        let ranked = failing.run(REPLY).await.unwrap();
        assert_eq!(failing.asked().len(), 2);
        assert_eq!(names(&ranked), names(&reply_ranking()));
    }

    #[test]
    fn a_question_for_someone_or_asking_someone_is_question_shaped() {
        // The first three as Stage 1 wrote them on the locked model.
        for query in [
            "put down a question for Anoop about whether the migration guide covers v1 \
             export format or only v2",
            "ask Anoop about migration guide coverage for v1 export format or just v2 and \
             wait until he replies before writing the migration guide",
            "create a question for Anoop to decide between v1 exports and v2 only before \
             Write the migration guide can move",
            "ask Priya to confirm the API rate limit before I finish the SDK docs",
            "put a question to Marcus about which database region we picked",
        ] {
            assert!(is_question_for_a_person_shaped(query), "{query:?}");
        }
    }

    #[test]
    fn an_ask_with_no_name_or_a_reply_to_a_comment_is_not_question_shaped() {
        for query in [
            // "ask" with no name after it.
            "ask about the pricing decision",
            "ask me questions until the spec is clear",
            "ask I guess",
            // A question that is not put to anyone.
            "show me the questions I still have to answer",
            "what is waiting on me?",
            // A reply to a comment is its own shape.
            "answer the question for Priya in the comments on the pricing page",
            // "question" and "for" must be next to each other.
            "the question is for later",
            // Questions as content: what follows is no person.
            "add these questions to the interview template",
            "convert this question to a task",
            "move the open questions for the Q3 review into the spec",
            "ask AI to summarise the launch notes",
            // Taken wrongly, and documented on the function: a person named
            // by a role is not read as a name.
            "questions for the platform team about the rollout",
        ] {
            assert!(!is_question_for_a_person_shaped(query), "{query:?}");
        }
    }

    const QUESTION: &str = "ask Anoop about migration guide coverage for v1 export format or \
         just v2 and wait until he replies before writing the migration guide";

    /// The ranking measured for [`QUESTION`] on the locked embedding model:
    /// the three tool skills and the one procedure `find_skills` returns.
    fn question_ranking() -> Vec<SkillCandidate> {
        vec![
            procedure("Deprecating and Migrating", 0.920, &["create_node"]),
            candidate("Bulk Import", 0.887, &["create_node"]),
            candidate("Schema Creation", 0.850, &["create_schema"]),
            candidate("Graph Editing", 0.844, &["update_node"]),
        ]
    }

    #[tokio::test]
    async fn a_question_for_someone_puts_the_procedure_that_creates_it_in_the_lane() {
        let searches = Searches::new(vec![
            (QUESTION, question_ranking()),
            (
                QUESTION_RETRIEVAL_QUERY,
                vec![
                    candidate("Node Creation", 0.86, &["create_node"]),
                    procedure(
                        "Answering a Question",
                        0.97,
                        &["request_input", "search_nodes"],
                    ),
                ],
            ),
        ]);
        let ranked = searches.run(QUESTION).await.unwrap();
        // The procedure the subject ranked is replaced, not kept beside it,
        // and the tool skills are as the first search left them.
        assert_eq!(
            names(&ranked),
            [
                "Answering a Question",
                "Bulk Import",
                "Schema Creation",
                "Graph Editing"
            ]
        );
        let judged = select_candidates(ranked);
        assert!(stage2_permitted_names(&judged).contains("request_input"));
        assert_eq!(
            searches.asked(),
            [
                (QUESTION.to_string(), RETRIEVAL_FETCH),
                (QUESTION_RETRIEVAL_QUERY.to_string(), ADD_RETRIEVAL_FETCH)
            ]
        );
    }

    #[test]
    fn a_new_feature_or_a_new_app_is_new_work_shaped() {
        for text in [
            "I want to add a new feature",
            "I want to build a new app",
            // As Stage 1 wrote them on the locked model.
            "add a new feature recurring tasks that repeat every week",
            "build a new app for tracking releases",
            "we need an application? no, a new application for field crews",
            "plan A New Feature for exports",
        ] {
            assert!(is_new_work_shaped(text), "{text:?}");
        }
    }

    #[test]
    fn a_change_to_existing_work_a_bug_or_a_record_is_not_new_work_shaped() {
        for text in [
            // A feature that exists.
            "rename the new feature's settings page",
            "add a sort by date option to the existing task list",
            // A small addition to something that exists, said as "a new
            // feature": one issue.
            "add a new feature to the existing task list: sort by date",
            // A bug, even in new work.
            "fix the bug where the export drops the last row",
            "there is a bug in a new feature we shipped",
            "the export is broken in a new feature we shipped",
            // Records whose names hold the words.
            "add a new feature request from Acme",
            "create a new feature flag for dark mode",
            // "New" must be right before the noun.
            "add a new idea for the app",
            "write a spec for the CSV export feature",
            "make a new task",
        ] {
            assert!(!is_new_work_shaped(text), "{text:?}");
        }
    }

    const NEW_WORK: &str = "build a new app for tracking releases";

    #[tokio::test]
    async fn a_request_for_new_work_puts_the_capabilitys_procedure_in_the_lane() {
        let searches = Searches::new(vec![
            (
                NEW_WORK,
                // The ranking measured for it on the locked embedding model:
                // the subject ranks the type skill and a release procedure.
                vec![
                    candidate("Schema Creation", 0.907, &["create_schema"]),
                    procedure("Shipping a Change", 0.907, &["update_node"]),
                    candidate("Node Creation", 0.879, &["create_node"]),
                    candidate("Graph Editing", 0.863, &["update_node"]),
                ],
            ),
            (
                NEW_WORK_RETRIEVAL_QUERY,
                vec![
                    procedure("Writing a Spec", 1.02, &["create_node"]),
                    procedure("Splitting a Spec into Issues", 0.93, &["create_node"]),
                    candidate("Schema Creation", 0.80, &["create_schema"]),
                ],
            ),
        ]);
        let ranked = searches.run(NEW_WORK).await.unwrap();
        // The procedure the subject ranked is replaced; the tool skills are
        // as the first search left them, and no tool skill of the second
        // search joins.
        assert_eq!(
            names(&ranked),
            [
                "Writing a Spec",
                "Schema Creation",
                "Node Creation",
                "Graph Editing"
            ]
        );
        assert_eq!(
            searches.asked(),
            [
                (NEW_WORK.to_string(), RETRIEVAL_FETCH),
                (NEW_WORK_RETRIEVAL_QUERY.to_string(), ADD_RETRIEVAL_FETCH)
            ]
        );
    }

    #[tokio::test]
    async fn a_request_that_is_not_new_work_gets_no_second_search() {
        let query = "add a sort by date option to the existing task list";
        let searches = Searches::new(vec![(
            query,
            vec![
                candidate("Graph Editing", 0.904, &["update_node"]),
                candidate("Node Creation", 0.85, &["create_node"]),
            ],
        )]);
        searches.run(query).await.unwrap();
        assert!(searches
            .asked()
            .iter()
            .all(|(q, _)| q != NEW_WORK_RETRIEVAL_QUERY));
    }

    #[tokio::test]
    async fn a_failed_second_search_for_new_work_leaves_the_ranking() {
        let first = vec![
            candidate("Schema Creation", 0.907, &["create_schema"]),
            procedure("Shipping a Change", 0.907, &["update_node"]),
        ];
        // No ranking is known for the capability query, so that search fails.
        let searches = Searches::new(vec![(NEW_WORK, first.clone())]);
        let ranked = searches.run(NEW_WORK).await.unwrap();
        assert_eq!(names(&ranked), names(&first));
    }

    #[tokio::test]
    async fn an_added_question_for_someone_is_searched_for_its_procedure_too() {
        // "create" makes it an add as well; the add's own search runs first.
        let query = "create a question for Anoop to decide between v1 exports and v2 only";
        let searches = Searches::new(vec![
            (
                query,
                vec![
                    procedure("Building and Changing a View", 0.878, &["create_node"]),
                    candidate("Bulk Import", 0.868, &["create_node"]),
                    candidate("Node Creation", 0.865, &["create_node"]),
                ],
            ),
            (
                QUESTION_RETRIEVAL_QUERY,
                vec![procedure("Answering a Question", 0.97, &["request_input"])],
            ),
        ]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(
            names(&ranked),
            ["Answering a Question", "Bulk Import", "Node Creation"]
        );
        assert_eq!(
            searches.asked()[0],
            (query.to_string(), ADD_RETRIEVAL_FETCH)
        );
    }

    #[tokio::test]
    async fn a_question_whose_lane_already_creates_it_is_not_searched_twice() {
        let query = "put a question to Marcus about which database region we picked";
        let searches = Searches::new(vec![(
            query,
            vec![
                procedure("Answering a Question", 0.902, &["request_input"]),
                candidate("Play Workflow State", 0.883, &["get_workflow_state"]),
            ],
        )]);
        let ranked = searches.run(query).await.unwrap();
        assert_eq!(
            names(&ranked),
            ["Answering a Question", "Play Workflow State"]
        );
        assert_eq!(searches.asked().len(), 1);
    }

    #[tokio::test]
    async fn a_question_whose_second_search_fails_or_finds_no_such_procedure_keeps_its_ranking() {
        // No ranking is registered for the second query, so that search errs.
        let failing = Searches::new(vec![(QUESTION, question_ranking())]);
        assert_eq!(
            names(&failing.run(QUESTION).await.unwrap()),
            names(&question_ranking())
        );
        assert_eq!(failing.asked().len(), 2);
        // A procedure that cannot create a question, or a tool skill that
        // can, does not take the lane.
        let unhelpful = Searches::new(vec![
            (QUESTION, question_ranking()),
            (
                QUESTION_RETRIEVAL_QUERY,
                vec![
                    procedure("Asking the User", 0.95, &["route_clarify"]),
                    candidate("Questions", 0.94, &["request_input"]),
                ],
            ),
        ]);
        assert_eq!(
            names(&unhelpful.run(QUESTION).await.unwrap()),
            names(&question_ranking())
        );
    }

    #[test]
    fn a_creating_skill_below_its_score_bar_does_not_count_as_reached() {
        let weak = candidate("Node Creation", 0.2, &["create_node"]);
        assert!(lacks_a_creating_skill(&[weak]));
        let strong = candidate("Node Creation", 0.8, &["create_node"]);
        assert!(!lacks_a_creating_skill(&[strong]));
    }

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: String::new(),
            parameters_schema: json!({}),
        }
    }

    #[test]
    fn stage1_offers_exactly_the_four_routing_tools() {
        let defs = stage1_tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                ROUTE_QUERY_TOOL,
                ROUTE_LOOKUP_TOOL,
                ROUTE_CLARIFY_TOOL,
                ROUTE_MULTI_TOOL
            ]
        );
    }

    #[test]
    fn route_query_parses_into_a_query_decision() {
        let d = parse_route_decision(ROUTE_QUERY_TOOL, r#"{"query":"create a schema"}"#);
        assert_eq!(d, Some(RouteDecision::Query("create a schema".into())));
    }

    #[test]
    fn route_clarify_parses_question_and_options() {
        let d = parse_route_decision(
            ROUTE_CLARIFY_TOOL,
            r#"{"question":"Which did you mean?","options":["Track debts","Search notes"]}"#,
        );
        assert_eq!(
            d,
            Some(RouteDecision::Clarify {
                question: "Which did you mean?".into(),
                options: vec!["Track debts".into(), "Search notes".into()],
            })
        );
    }

    #[test]
    fn clarify_without_options_still_parses() {
        // `options` is optional on the wire so a model omitting it does not
        // cost the turn; the contract's "be specific" requirement is enforced
        // by the tool description, not by rejecting the call.
        let d = parse_route_decision(ROUTE_CLARIFY_TOOL, r#"{"question":"Which one?"}"#);
        assert!(matches!(d, Some(RouteDecision::Clarify { .. })));
    }

    #[test]
    fn unknown_tool_or_blank_query_yields_no_decision() {
        assert!(parse_route_decision("search_nodes", r#"{"query":"x"}"#).is_none());
        assert!(parse_route_decision(ROUTE_QUERY_TOOL, r#"{"query":"   "}"#).is_none());
        assert!(parse_route_decision(ROUTE_QUERY_TOOL, "not json").is_none());
    }

    #[test]
    fn route_multi_parses_two_or_more_queries() {
        let d = parse_route_decision(
            ROUTE_MULTI_TOOL,
            r#"{"queries":["log a $42 lunch expense","remind me to follow up with Sarah Friday"]}"#,
        );
        assert_eq!(
            d,
            Some(RouteDecision::Multi(vec![
                "log a $42 lunch expense".into(),
                "remind me to follow up with Sarah Friday".into(),
            ]))
        );
    }

    #[test]
    fn route_multi_with_fewer_than_two_usable_queries_yields_no_decision() {
        // A single-element array is not a genuine compound intent — the model
        // over-called route_multi for what should have been route_query.
        // Falling through to "no decision" (unrouted retrieval on the raw
        // message) beats trusting a one-element "multi".
        assert!(parse_route_decision(ROUTE_MULTI_TOOL, r#"{"queries":["one thing"]}"#).is_none());
        // Blank entries don't count toward the two-or-more requirement.
        assert!(
            parse_route_decision(ROUTE_MULTI_TOOL, r#"{"queries":["one thing","   "]}"#).is_none()
        );
        assert!(parse_route_decision(ROUTE_MULTI_TOOL, r#"{"queries":[]}"#).is_none());
    }

    #[test]
    fn a_rejected_route_multi_is_tagged_apart_from_no_decision() {
        // The over-called route_multi above yields no decision, but the log tag
        // must still say route_multi was attempted — otherwise the routing eval
        // scores a single intent split into "multi" as a clean turn.
        assert_eq!(undecided_routing_tag([ROUTE_MULTI_TOOL]), "multi_rejected");
        assert_eq!(
            undecided_routing_tag(["search_nodes", ROUTE_MULTI_TOOL]),
            "multi_rejected"
        );
        assert_eq!(undecided_routing_tag([ROUTE_QUERY_TOOL]), "none");
        assert_eq!(undecided_routing_tag(std::iter::empty()), "none");
    }

    #[test]
    fn route_multi_trims_and_drops_blank_entries_among_valid_ones() {
        let d = parse_route_decision(
            ROUTE_MULTI_TOOL,
            r#"{"queries":["  log expense  ","","  set reminder  "]}"#,
        );
        assert_eq!(
            d,
            Some(RouteDecision::Multi(vec![
                "log expense".into(),
                "set reminder".into(),
            ]))
        );
    }

    #[test]
    fn blast_radius_derives_from_the_tool_whitelist() {
        assert!(!skill_is_mutating(&candidate(
            "research",
            0.5,
            &["search_nodes", "get_node"]
        )));
        assert!(skill_is_mutating(&candidate(
            "schema",
            0.5,
            &["create_schema", "get_node"]
        )));
        // A single write tool among reads is enough to raise the bar.
        assert!(skill_is_mutating(&candidate(
            "deletion",
            0.5,
            &["search_nodes", "delete_node"]
        )));
    }

    #[test]
    fn an_unrecognised_whitelist_tool_is_treated_as_mutating() {
        // Fail-safe: a typo, a renamed tool, or a future externally-registered
        // one is of unknown blast radius, so it takes the higher bar rather
        // than defaulting to read-only.
        let ghost = candidate("ghost", 0.2, &["delete_everything_v2"]);
        assert!(skill_is_mutating(&ghost));
        assert!(
            !clears_score_gate(&ghost),
            "0.2 clears the read bar but must not clear the mutating one"
        );
    }

    #[test]
    fn mutating_skills_carry_a_strictly_higher_bar() {
        // Compile-time: ADR-038 requires the expensive error — firing the
        // wrong *mutating* tool — to be gated harder than a wrong read. Tuning
        // the values is expected; inverting the ordering is not, so it fails
        // the build rather than a test run.
        const _: () = assert!(MUTATING_SKILL_SCORE_BAR > READ_SKILL_SCORE_BAR);
        let read = candidate("research", 0.2, &["search_nodes"]);
        let write = candidate("schema", 0.2, &["create_schema"]);
        // Identical score, different verdict — the bar is a property of the
        // matched skill, not a single global constant.
        assert!(clears_score_gate(&read));
        assert!(!clears_score_gate(&write));
    }

    #[test]
    fn destructive_skills_carry_a_strictly_higher_bar_than_other_mutations() {
        // Compile-time, matching the read/mutating assertion above: the values
        // are expected to be tuned, the ladder's ordering is not.
        const _: () = assert!(DESTRUCTIVE_SKILL_SCORE_BAR > MUTATING_SKILL_SCORE_BAR);

        // Identical score, three different verdicts — one rung per blast radius.
        let read = candidate("research", 0.35, &["search_nodes"]);
        let mutating = candidate("editing", 0.35, &["update_node"]);
        let destructive = candidate("deletion", 0.35, &["delete_node"]);
        assert!(clears_score_gate(&read));
        assert!(clears_score_gate(&mutating));
        assert!(
            !clears_score_gate(&destructive),
            "a skill that can irreversibly remove user data must clear a higher bar than one \
             that merely writes"
        );
    }

    /// The invariant itself, asserted on the helper that owns it rather than
    /// only through its two consumers.
    ///
    /// `stage2_permitted_names` and `declare_write_tool_fields` each pin the
    /// tool-less case against their own user-visible outcome, which is the
    /// right test for them but leaves the rule specified only as a property
    /// of two callers. The rule is meant to be inheritable — a third consumer
    /// gets it by calling this — so it is pinned here directly.
    ///
    /// The below-bar case is the one no consumer test reaches: both use
    /// gate-clearing candidates throughout, so nothing else exercises the
    /// `clears_score_gate` half of the conjunction rejecting a candidate that
    /// *does* bear tools.
    #[test]
    fn top_tool_bearing_score_ignores_tool_less_and_below_bar_candidates() {
        // A tool-less candidate scoring above everything must not raise the
        // result: the winner is the top *tool-bearing* candidate, not the top
        // candidate.
        let schema_hit = candidate("Meeting Note", 1.0, &[]);
        let skill = candidate("Node Creation", 0.7, &["create_node"]);
        let score = top_tool_bearing_score([&schema_hit, &skill].into_iter());
        assert_eq!(
            score, 0.7,
            "a candidate whitelisting no tool has no stake in which tool-bearing candidate wins"
        );

        // A tool-bearing candidate *below its own bar* is equally out of the
        // running — it can never be offered, so it cannot set the bar for one
        // that can. 0.20 clears the read bar but not the mutating bar its
        // `create_node` whitelist earns it.
        let below_bar = candidate("Weak Creation", 0.20, &["create_node"]);
        assert!(!clears_score_gate(&below_bar));
        let reader = candidate("Research", 0.18, &["search_nodes"]);
        let score = top_tool_bearing_score([&below_bar, &reader].into_iter());
        assert_eq!(
            score, 0.18,
            "a tool-bearing candidate that cannot clear its own bar must not raise the score a \
             gate-clearing candidate is measured against"
        );

        // No tool-bearing candidate at all folds to the seed. `NEG_INFINITY`
        // is what makes the empty set impose no ceiling rather than silently
        // excluding everyone: any real score clears each consumer's
        // `score >= max` comparison against it.
        let other = candidate("Sprint", 0.9, &[]);
        assert_eq!(
            top_tool_bearing_score([&schema_hit, &other].into_iter()),
            f32::NEG_INFINITY
        );
    }

    #[test]
    fn a_destructive_skill_that_only_places_cannot_put_delete_node_in_reach() {
        // The regression this pins: `Node Deletion` was retrieved as a candidate on
        // turns that recorded a decision, marked a status, and set a due date.
        // Because the surface was the union across every eligible candidate, it
        // contributed `delete_node` merely by placing — while the tool the turn
        // actually needed was absent unless some other candidate happened to
        // whitelist it.
        let all = vec![
            tool("create_node"),
            tool("search_nodes"),
            tool("delete_node"),
        ];
        let cands = vec![
            candidate("Node Creation", 0.8, &["create_node", "search_nodes"]),
            candidate("Node Deletion", 0.5, &["delete_node", "search_nodes"]),
        ];
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();

        assert!(
            names.contains(&"create_node"),
            "the winning skill's own tool must still be offered: {names:?}"
        );
        assert!(
            !names.contains(&"delete_node"),
            "a destructive skill that placed but did not win retrieval must not put delete_node \
             in reach: {names:?}"
        );
        // The runner-up's non-destructive tools are unaffected — this narrows
        // destructive admission only, it does not drop losing candidates.
        assert!(names.contains(&"search_nodes"));
    }

    #[test]
    fn a_destructive_skill_that_wins_retrieval_still_offers_delete_node() {
        // The regression the change could plausibly cause. Deletion must keep
        // working for requests that actually ask for it.
        let all = vec![tool("create_node"), tool("delete_node"), tool("get_node")];
        let cands = vec![
            candidate("Node Deletion", 0.7, &["delete_node", "get_node"]),
            candidate("Node Creation", 0.5, &["create_node"]),
        ];
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"delete_node"),
            "a genuine deletion match must still be able to delete: {names:?}"
        );
    }

    #[test]
    fn a_zero_tool_candidate_cannot_withhold_the_winning_skill_s_destructive_tool() {
        // Retrieval returns schema-kind candidates (`tools: []`) in the same
        // list this consumes, and the lexical backstop that recovers a schema
        // named outright in the query pins it above a genuinely-matching
        // skill's cosine score. Scoring highest must not make it the "winner"
        // for a decision it has no stake in — it owns no tools at all.
        let all = vec![tool("delete_node"), tool("search_nodes")];
        let cands = vec![
            candidate("Meeting Note", 0.95, &[]),
            candidate("Node Deletion", 0.7, &["delete_node", "search_nodes"]),
        ];
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"delete_node"),
            "a skill that won retrieval among tool-bearing candidates must keep its destructive \
             tool regardless of a co-occurring zero-tool candidate's score: {names:?}"
        );
        // And the log agrees nothing was withheld — the two read the same rule.
        assert!(destructive_tools_withheld(&cands).is_empty());
    }

    #[test]
    fn destructive_admission_does_not_depend_on_candidate_order() {
        // `stage2_tools` picks the winner by explicit max, so a caller that
        // stopped sorting by score cannot silently widen the destructive
        // surface.
        let all = vec![tool("create_node"), tool("delete_node")];
        let ascending = vec![
            candidate("Node Deletion", 0.5, &["delete_node"]),
            candidate("Node Creation", 0.8, &["create_node"]),
        ];
        let descending = vec![
            candidate("Node Creation", 0.8, &["create_node"]),
            candidate("Node Deletion", 0.5, &["delete_node"]),
        ];
        let names = |c: &[SkillCandidate]| -> Vec<String> {
            let mut n: Vec<String> = stage2_tools(c, &all)
                .iter()
                .map(|t| t.name.clone())
                .collect();
            n.sort();
            n
        };
        assert_eq!(names(&ascending), names(&descending));
        assert!(!names(&ascending).contains(&"delete_node".to_string()));
    }

    #[test]
    fn a_lone_destructive_candidate_is_never_left_with_an_empty_surface() {
        // It wins by default (it is the only eligible candidate), so nothing is
        // withheld and the existing fail-open branches stay untouched.
        let all = vec![tool("delete_node"), tool("create_node")];
        let cands = vec![candidate("Node Deletion", 0.9, &["delete_node"])];
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["delete_node"]);
    }

    #[test]
    fn a_destructive_skill_below_its_bar_is_ineligible_everywhere() {
        // `clears_score_gate` is consulted independently by three sites, so the
        // rank-1 half of the fix has to hold at each of them rather than only
        // at the one that scopes tools.
        let all = vec![tool("delete_node"), tool("search_nodes")];
        // Above MUTATING (0.30), below DESTRUCTIVE — the band the rank-1
        // `Node Deletion` turns landed in.
        let cands = vec![candidate("Node Deletion", 0.35, &["delete_node"])];

        assert_eq!(
            routed_skill_names(&cands),
            "",
            "must not be logged as routed"
        );
        assert!(
            render_candidates_for_prompt(&cands).is_none(),
            "must not be rendered into the Stage-2 prompt"
        );
        // No eligible candidate at all -> the existing fail-open branch, not a
        // scoped surface built from an ineligible skill.
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"search_nodes"));
    }

    #[test]
    fn an_unrecognised_tool_name_is_mutating_but_not_destructive() {
        // Deliberate asymmetry — see `removes_user_data_tool`. An unknown name
        // must not attract the strictest bar in the system, and a later
        // "consistency" cleanup that flips it would quietly raise the bar on
        // every skill with a typo'd whitelist.
        let unknown = candidate("plugin", 0.9, &["some_external_tool"]);
        assert!(skill_is_mutating(&unknown));
        assert!(!skill_is_destructive(&unknown));
        assert_eq!(score_bar_for(&unknown), MUTATING_SKILL_SCORE_BAR);
    }

    #[test]
    fn destructive_candidates_rejected_by_the_bar_are_reported_for_the_log() {
        // The band between the mutating and destructive bars — where a real
        // deletion request would be silently dropped if the bar is too high.
        let cands = vec![
            candidate("Node Deletion", 0.35, &["delete_node"]),
            candidate("Node Creation", 0.9, &["create_node"]),
        ];
        let rejected = destructive_candidates_below_bar(&cands);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].0, "Node Deletion");

        // A deletion match that clears the bar is not "rejected" — it is
        // simply routed, and must not show up as evidence the bar is wrong.
        let ok = vec![candidate("Node Deletion", 0.9, &["delete_node"])];
        assert!(destructive_candidates_below_bar(&ok).is_empty());

        // Nor does a non-destructive skill below its own (lower) bar.
        let unrelated = vec![candidate("Research & Search", 0.01, &["search_nodes"])];
        assert!(destructive_candidates_below_bar(&unrelated).is_empty());
    }

    #[test]
    fn withheld_destructive_tools_are_reported_for_the_log() {
        let placed = vec![
            candidate("Node Creation", 0.8, &["create_node"]),
            candidate("Node Deletion", 0.5, &["delete_node"]),
        ];
        assert_eq!(destructive_tools_withheld(&placed), vec!["delete_node"]);

        // Nothing withheld when the destructive skill wins, and nothing
        // withheld on an ordinary turn — this must stay quiet in the log.
        let won = vec![
            candidate("Node Deletion", 0.8, &["delete_node"]),
            candidate("Node Creation", 0.5, &["create_node"]),
        ];
        assert!(destructive_tools_withheld(&won).is_empty());
        let ordinary = vec![candidate("Node Creation", 0.8, &["create_node"])];
        assert!(destructive_tools_withheld(&ordinary).is_empty());
    }

    #[test]
    fn candidates_below_their_bar_are_never_rendered() {
        let cands = vec![
            candidate("weak", 0.01, &["search_nodes"]),
            candidate("strong", 0.9, &["search_nodes"]),
        ];
        let rendered = render_candidates_for_prompt(&cands).expect("one candidate is eligible");
        assert!(rendered.contains("strong"));
        assert!(!rendered.contains("weak instructions"));
    }

    #[test]
    fn routed_skill_names_lists_only_gate_clearing_candidates() {
        let cands = vec![
            candidate("Research & Search", 0.9, &["search_nodes"]),
            candidate("Below The Bar", 0.01, &["search_nodes"]),
            candidate("Node Creation", 0.9, &["search_nodes"]),
        ];
        assert_eq!(
            routed_skill_names(&cands),
            "Research & Search, Node Creation"
        );
    }

    #[test]
    fn routed_skill_names_is_empty_when_nothing_clears_the_gate() {
        // Distinct from "retrieval returned nothing" only in the candidate
        // count logged alongside it; the scraper omits the marker either way.
        let cands = vec![candidate("weak", 0.001, &["create_schema"])];
        assert_eq!(routed_skill_names(&cands), "");
    }

    #[test]
    fn routed_skill_names_matches_what_is_rendered_into_the_prompt() {
        // The field exists to answer "which skill was this turn routed to", so
        // it has to name the same set the model actually sees. Asserting the
        // two agree keeps the log honest if either filter later changes.
        let cands = vec![
            candidate("Graph Editing", 0.9, &["search_nodes"]),
            candidate("Excluded", 0.001, &["search_nodes"]),
        ];
        let rendered = render_candidates_for_prompt(&cands).expect("one is eligible");
        for name in routed_skill_names(&cands).split(", ") {
            assert!(
                rendered.contains(name),
                "{name} logged as routed but absent from the prompt block"
            );
        }
        assert!(!rendered.contains("Excluded"));
    }

    #[test]
    fn no_eligible_candidates_renders_nothing() {
        let cands = vec![candidate("weak", 0.001, &["create_schema"])];
        assert!(render_candidates_for_prompt(&cands).is_none());
    }

    fn names(candidates: &[SkillCandidate]) -> Vec<&str> {
        candidates.iter().map(|c| c.name.as_str()).collect()
    }

    #[test]
    fn a_lookup_that_does_not_lead_does_not_cost_a_write_skill_its_place() {
        // The measured shape: the lookup placed second and Schema Creation
        // fell to fourth, taking `create_schema` off the surface.
        let ranked = vec![
            candidate("Graph Editing", 0.891, &["update_node", "search_nodes"]),
            candidate("Research & Search", 0.888, &["search_semantic", "get_node"]),
            candidate("Organization", 0.882, &["create_relationship"]),
            candidate("Schema Creation", 0.859, &["create_schema"]),
            candidate("Node Deletion", 0.840, &["delete_node"]),
        ];
        assert_eq!(
            names(&select_candidates(ranked)),
            vec![
                "Graph Editing",
                "Research & Search",
                "Organization",
                "Schema Creation"
            ],
            "one more is kept, and only one"
        );
    }

    #[test]
    fn a_lookup_that_leads_takes_no_extra_candidate() {
        let ranked = vec![
            candidate("Research & Search", 0.94, &["search_semantic"]),
            candidate("Schema Creation", 0.80, &["create_schema"]),
            candidate("Node Deletion", 0.79, &["delete_node"]),
            candidate("Node Creation", 0.78, &["create_node"]),
        ];
        assert_eq!(select_candidates(ranked).len(), RETRIEVAL_TOP_K);
    }

    #[test]
    fn write_skills_alone_keep_the_usual_bound() {
        let ranked = vec![
            candidate("Node Creation", 0.9, &["create_node"]),
            candidate("Graph Editing", 0.8, &["update_node"]),
            candidate("Schema Creation", 0.7, &["create_schema"]),
            candidate("Organization", 0.6, &["create_relationship"]),
        ];
        assert_eq!(select_candidates(ranked).len(), RETRIEVAL_TOP_K);
    }

    #[test]
    fn a_second_read_only_skill_behind_a_leading_lookup_still_yields_a_place() {
        // The leader takes no extra for itself. The read-only skill behind it
        // did take a write skill's place, so that place is given back.
        let ranked = vec![
            candidate("Research & Search", 0.94, &["search_semantic"]),
            candidate(
                "Play Workflow State",
                0.80,
                &["get_workflow_state", "search_nodes"],
            ),
            candidate("Node Creation", 0.79, &["create_node"]),
            candidate("Schema Creation", 0.78, &["create_schema"]),
        ];
        assert_eq!(
            names(&select_candidates(ranked)),
            vec![
                "Research & Search",
                "Play Workflow State",
                "Node Creation",
                "Schema Creation"
            ]
        );
    }

    #[test]
    fn a_fourth_candidate_below_its_bar_is_not_kept() {
        // It would never be rendered or offered: the extra place is for a
        // skill the turn can actually use.
        let ranked = vec![
            candidate("Graph Editing", 0.9, &["update_node"]),
            candidate("Research & Search", 0.8, &["search_semantic"]),
            candidate("Organization", 0.7, &["create_relationship"]),
            candidate("Schema Creation", 0.2, &["create_schema"]),
        ];
        assert_eq!(select_candidates(ranked).len(), RETRIEVAL_TOP_K);
    }

    #[test]
    fn a_displaced_read_only_skill_is_not_restored() {
        // The extra place exists to give a write tool back. A read-only skill
        // in fourth has none to give.
        let ranked = vec![
            candidate("Graph Editing", 0.9, &["update_node"]),
            candidate("Research & Search", 0.8, &["search_semantic"]),
            candidate("Organization", 0.7, &["create_relationship"]),
            candidate(
                "Play Workflow State",
                0.6,
                &["get_workflow_state", "search_nodes"],
            ),
        ];
        assert_eq!(select_candidates(ranked).len(), RETRIEVAL_TOP_K);
    }

    #[test]
    fn a_lookup_outside_the_window_changes_nothing() {
        let ranked = vec![
            candidate("Node Creation", 0.9, &["create_node"]),
            candidate("Graph Editing", 0.8, &["update_node"]),
            candidate("Schema Creation", 0.7, &["create_schema"]),
            candidate("Research & Search", 0.6, &["search_semantic"]),
        ];
        assert_eq!(
            names(&select_candidates(ranked)),
            vec!["Node Creation", "Graph Editing", "Schema Creation"]
        );
    }

    fn procedure(name: &str, score: f32, tools: &[&str]) -> SkillCandidate {
        SkillCandidate {
            role: SkillRole::Procedure,
            ..candidate(name, score, tools)
        }
    }

    #[test]
    fn a_procedure_takes_no_place_from_a_tool_skill() {
        // It outscores every tool skill, and is kept in addition to the three
        // the window holds.
        let ranked = vec![
            procedure("Completing an Issue", 0.95, &["update_node"]),
            candidate("Node Deletion", 0.9, &["delete_node"]),
            candidate("Graph Editing", 0.8, &["update_node"]),
            candidate("Organization", 0.7, &["create_relationship"]),
        ];
        assert_eq!(
            names(&select_candidates(ranked)),
            vec![
                "Node Deletion",
                "Graph Editing",
                "Organization",
                "Completing an Issue"
            ]
        );
    }

    #[test]
    fn only_the_best_procedure_is_kept() {
        let ranked = vec![
            procedure("Reviewing an Issue", 0.9, &["create_node"]),
            procedure("Writing a Spec", 0.8, &["create_node"]),
            candidate("Graph Editing", 0.7, &["update_node"]),
        ];
        assert_eq!(
            names(&select_candidates(ranked)),
            vec!["Graph Editing", "Reviewing an Issue"]
        );
    }

    #[test]
    fn a_procedure_never_leads_the_turn() {
        // Above the deletion skill, it would otherwise make that skill not the
        // top score and withhold `delete_node`.
        let candidates = vec![
            procedure("Completing an Issue", 0.95, &["update_node"]),
            candidate("Node Deletion", 0.9, &["delete_node"]),
        ];
        assert_eq!(
            leading_tool_bearing_candidate(&candidates).map(|c| c.name.as_str()),
            Some("Node Deletion")
        );
        assert!(stage2_permitted_names(&candidates).contains("delete_node"));
    }

    #[test]
    fn a_procedure_does_not_count_as_a_skill_that_can_create_a_record() {
        // Recording a Decision holds `create_node`, and still leaves the add
        // without a tool skill that leads it.
        let ranked = vec![
            candidate("Graph Editing", 0.9, &["update_node"]),
            procedure("Recording a Decision", 0.85, &["create_node"]),
        ];
        assert!(lacks_a_creating_skill(&ranked));
        let with_creator = vec![
            candidate("Node Creation", 0.9, &["create_node"]),
            procedure("Recording a Decision", 0.85, &["create_node"]),
        ];
        assert!(!lacks_a_creating_skill(&with_creator));
    }

    #[test]
    fn fewer_candidates_than_the_bound_are_all_kept() {
        let ranked = vec![
            candidate("Graph Editing", 0.9, &["update_node"]),
            candidate("Research & Search", 0.8, &["search_semantic"]),
        ];
        assert_eq!(select_candidates(ranked).len(), 2);
        assert!(select_candidates(Vec::new()).is_empty());
    }

    #[test]
    fn a_question_or_a_retrieval_verb_makes_a_message_lookup_shaped() {
        for message in [
            "How do we onboard a new sponsor?",
            "what is the merge gate",
            "  Why did we pick sqlite  ",
            "could you add a task?",
            "the retry policy, how does it work?",
            "find the record for the Lisbon offsite",
            "Explain our retry policy",
            "list the specs we have on sync",
            "tell me how we onboard a sponsor",
            "Look up the release checklist",
        ] {
            assert!(is_lookup_shaped(message), "{message:?}");
        }
        for message in [
            "Add a task to renew the domain",
            "however you like, mark it done",
            "whatever",
            "finding nothing, mark it done",
            "",
        ] {
            assert!(!is_lookup_shaped(message), "{message:?}");
        }
    }

    #[test]
    fn the_message_is_asked_about_first_only_as_a_question_with_turns_ahead_of_it() {
        let blended = "PRIOR CONTEXT: …\nCURRENT REQUEST: How do we onboard a sponsor?";
        let question = "How do we onboard a sponsor?";
        assert!(asks_about_the_message_first(blended, question, false));
        // The first turn of a chat: the blended view is the message.
        assert!(!asks_about_the_message_first(question, question, false));
        // Not a question.
        assert!(!asks_about_the_message_first(
            "PRIOR CONTEXT: …",
            "mark it paid",
            false
        ));
        // An answer to a clarifying question, whatever its punctuation.
        assert!(!asks_about_the_message_first(
            blended,
            "the client ones?",
            true
        ));
    }

    #[test]
    fn a_full_width_question_mark_is_a_question_mark() {
        assert!(is_lookup_shaped("これは何ですか？"));
    }

    #[test]
    fn route_lookup_parses_into_a_lookup_decision() {
        assert_eq!(
            parse_route_decision(
                ROUTE_LOOKUP_TOOL,
                r#"{"topic":" how invoices get approved "}"#
            ),
            Some(RouteDecision::Lookup(
                "how invoices get approved".to_string()
            )),
            "the topic is trimmed"
        );
    }

    #[test]
    fn a_lookup_with_no_topic_yields_no_decision() {
        // Nothing to search for: fall through to retrieval on the raw message
        // rather than run a lookup for the empty string.
        assert_eq!(
            parse_route_decision(ROUTE_LOOKUP_TOOL, r#"{"topic":"  "}"#),
            None
        );
        assert_eq!(parse_route_decision(ROUTE_LOOKUP_TOOL, "{}"), None);
    }

    #[test]
    fn a_question_about_the_workspace_opens_with_a_question_word_and_is_not_about_the_assistant() {
        for message in [
            "How do we onboard a new reviewer?",
            "  how do we decide which cycle a slipped spec moves into？ ",
            "Who approves a change to a cycle's capacity?",
            "When did we sign off Kestrel?",
            "What's the weather like in Tokyo today?",
            // Asked without a question mark: after "tell me", as "how many",
            // or as a polite request to read.
            "Tell me how many tasks are assigned Anoop",
            "Let me know what is due on Friday",
            "How many tasks are assigned to Norbert",
            "Could you check the status of tasks assigned to Anoop",
            "Please list the tasks assigned to Anoop",
            "Can you show me the open tasks",
            "Please could you list the tasks assigned to Anoop",
        ] {
            assert!(asks_what_the_workspace_holds(message), "{message:?}");
        }
        for message in [
            // About the assistant.
            "Which skills do you have?",
            "what can you do?",
            "which of your skills would I use to delete something?",
            "What are you able to do, yourself?",
            "What skills are available?",
            "Which tools are there for deleting something?",
            "How does this assistant work?",
            // Suggestions.
            "How about a task for that?",
            "What about adding Harbour as a planning cycle?",
            "What if we moved the review to Friday?",
            "Why not close the Q4 cycle?",
            "Why don't we close the Q4 cycle?",
            // A skill, a tool or an assistant the user keeps records of:
            // left out by the word, and routed as Stage 1 routes it.
            "Which tool do we use for deploys?",
            // A question word, and no question.
            "When the review is done, mark it signed off",
            "Which reminds me, add a note about the offsite",
            "What I need is a new task to call the vendor",
            "how do we decide which cycle a slipped spec moves into",
            // Without a question mark, and asking for a change as well.
            "Tell me when it is Friday and mark the task done",
            "How many tasks are open, close the old ones",
            "Could you list the tasks and delete the old ones",
            "Could you check off the pricing task",
            "Could you check the status of the task and mark it done",
            "Please list the tasks, then complete the old ones",
            "Could you show the open tasks and reschedule them",
            "Tell me how many tasks are open and cancel the rest",
            // No question word.
            "Could you add Harbour as a planning cycle?",
            "find the record for the Lisbon offsite",
            "mark it booked",
            "?",
            "",
        ] {
            assert!(!asks_what_the_workspace_holds(message), "{message:?}");
        }
    }

    #[test]
    fn a_greeting_on_its_own_is_not_routed() {
        for message in [
            "hi",
            "Hello there!",
            "thanks, that helps",
            "Thank you so much",
            "good morning",
        ] {
            assert!(is_only_a_greeting(message), "{message:?}");
            assert_eq!(
                decision_on_the_message_alone(
                    message,
                    false,
                    Some(RouteDecision::Clarify {
                        question: "What do you mean?".to_string(),
                        options: Vec::new(),
                    }),
                ),
                None,
                "{message:?}"
            );
            assert_eq!(
                decision_on_the_message_alone(
                    message,
                    false,
                    Some(RouteDecision::Lookup("x".to_string()))
                ),
                None,
                "{message:?}"
            );
        }
        // Agreement, a request beside the greeting, or nothing at all.
        for message in [
            "ok",
            "yes",
            "great",
            "hi, add a task to call the bank",
            "thanks, now delete it",
            "",
            "?",
        ] {
            assert!(!is_only_a_greeting(message), "{message:?}");
        }
        // A query for a greeting stands: the loop runs it as it would any.
        let query = Some(RouteDecision::Query("greet".to_string()));
        assert_eq!(
            decision_on_the_message_alone("hi", false, query.clone()),
            query
        );
    }

    #[test]
    fn a_clarification_of_a_request_about_what_waits_on_the_user_is_a_query_of_the_message() {
        let clarify = || {
            Some(RouteDecision::Clarify {
                question: "Which item do you mean?".to_string(),
                options: vec![],
            })
        };
        for message in [
            "What's waiting on me? Go ahead and resolve the open question.",
            "show what is pending for my answer",
            "anything outstanding for me?",
        ] {
            assert!(asks_what_waits_on_the_user(message), "{message:?}");
            assert_eq!(
                decision_on_the_message_alone(message, false, clarify()),
                Some(RouteDecision::Query(message.trim().to_string())),
                "{message:?}"
            );
        }
        // What waits on someone else, or on nothing, is not this shape, and
        // its clarification stands.
        for message in [
            "what is Anoop waiting on?",
            "the build is waiting on the review",
            "waiting",
        ] {
            assert!(!asks_what_waits_on_the_user(message), "{message:?}");
            assert_eq!(
                decision_on_the_message_alone(message, false, clarify()),
                clarify(),
                "{message:?}"
            );
        }
    }

    #[test]
    fn a_clarification_of_a_request_for_new_work_is_a_query_of_the_message() {
        let clarify = || {
            Some(RouteDecision::Clarify {
                question: "Which do you mean?".to_string(),
                options: vec![
                    "Authoring a Skill".to_string(),
                    "Creating an Issue".to_string(),
                ],
            })
        };
        assert_eq!(
            decision_on_the_message_alone(" I want to add a new feature ", false, clarify()),
            Some(RouteDecision::Query(
                "I want to add a new feature".to_string()
            ))
        );
        // A clarification of anything else stands.
        assert_eq!(
            decision_on_the_message_alone("fix it", false, clarify()),
            clarify()
        );
        assert_eq!(
            decision_on_the_message_alone("help me manage our roadmap", false, clarify()),
            clarify()
        );
        // So does a query Stage 1 made of new work: it already goes to
        // retrieval, which reads the shape.
        let query = Some(RouteDecision::Query(
            "build a new app for tracking releases".to_string(),
        ));
        assert_eq!(
            decision_on_the_message_alone(
                "I want to build a new app for tracking our releases",
                false,
                query.clone()
            ),
            query
        );
    }

    #[test]
    fn a_query_for_a_question_about_the_workspace_is_a_lookup_of_the_message() {
        assert_eq!(
            decision_on_the_message_alone(
                " How do we onboard a new reviewer? ",
                false,
                Some(RouteDecision::Query("onboard a new reviewer".to_string())),
            ),
            Some(RouteDecision::Lookup(
                "How do we onboard a new reviewer".to_string()
            ))
        );
    }

    #[test]
    fn every_other_decision_on_the_message_alone_stands() {
        let query = Some(RouteDecision::Query("describe your own skills".to_string()));
        assert_eq!(
            decision_on_the_message_alone("Which skills do you have?", false, query.clone()),
            query,
            "a question about the assistant stays a query"
        );
        let write = Some(RouteDecision::Query("add a planning cycle".to_string()));
        assert_eq!(
            decision_on_the_message_alone(
                "Could you add Harbour as a planning cycle?",
                false,
                write.clone()
            ),
            write,
            "a request that only ends in a question mark stays a query"
        );
        let lookup = Some(RouteDecision::Lookup("the merge gate".to_string()));
        assert_eq!(
            decision_on_the_message_alone("What is the merge gate?", false, lookup.clone()),
            lookup
        );
        let split = Some(RouteDecision::Multi(vec![
            "track deprecations".to_string(),
            "find notes on rate limiting".to_string(),
        ]));
        assert_eq!(
            decision_on_the_message_alone("How do we do both?", false, split.clone()),
            split
        );
        assert_eq!(
            decision_on_the_message_alone("How do we do it?", false, None),
            None
        );
        let suggestion = Some(RouteDecision::Query("add a task".to_string()));
        assert_eq!(
            decision_on_the_message_alone("How about a task for that?", false, suggestion.clone()),
            suggestion,
            "a suggestion that opens with a question word stays a query"
        );
    }

    #[test]
    fn a_list_of_a_named_type_is_a_lookup_of_the_message() {
        let query = |q: &str| Some(RouteDecision::Query(q.to_string()));
        for message in [
            "list the specs we have on sync",
            "Please find the decisions about pricing",
            "show me my tasks",
        ] {
            assert!(asks_only_to_list(message), "{message:?}");
            assert_eq!(
                decision_on_the_message_alone(message, true, query("x")),
                Some(RouteDecision::Lookup(message.to_string())),
                "{message:?}"
            );
        }
        // The same shape about something that is not a record type stays the
        // query Stage 1 wrote: the caller says whether the message names one.
        assert_eq!(
            decision_on_the_message_alone(
                "list open conflicts",
                false,
                query("list open conflicts")
            ),
            query("list open conflicts")
        );
        // A write beside the list, or no list verb, is not a lookup.
        for message in [
            "list the specs and delete the old ones",
            "add a spec for sync",
            "the specs on sync",
        ] {
            assert!(!asks_only_to_list(message), "{message:?}");
            assert_eq!(
                decision_on_the_message_alone(message, true, query("x")),
                query("x"),
                "{message:?}"
            );
        }
    }

    #[test]
    fn a_settled_lookup_is_decided_without_asking_stage_one() {
        let first = "How many tasks are assigned to Anoop?";
        // A chat's first message: the one pass is the message by itself.
        assert_eq!(
            lookup_without_stage1(first, first, false),
            Some(RouteDecision::Lookup(
                "How many tasks are assigned to Anoop".to_string()
            ))
        );
        // Turns ahead of it: asked by itself first, because it is a lookup.
        let blended = "Earlier we set up cycles.\nHow many tasks are assigned to Anoop?";
        assert_eq!(
            lookup_without_stage1(blended, first, false),
            Some(RouteDecision::Lookup(
                "How many tasks are assigned to Anoop".to_string()
            ))
        );
        // Without a question mark, in the openings the override reads.
        assert!(lookup_without_stage1(
            "Tell me how many tasks are assigned Anoop",
            "Tell me how many tasks are assigned Anoop",
            false
        )
        .is_some());
    }

    /// The lookups the grounding eval asks are all settled. "assigned" and
    /// "launch" are not words that ask for a change.
    #[test]
    fn the_grounding_eval_lookups_are_settled_without_stage_one() {
        for message in [
            "How many tasks are assigned to Anoop?",
            "Tell me how many tasks are assigned Anoop",
            "How many tasks are assigne to Anoop Nair?",
            "How many tasks are assigned to Norbert",
            "Could you check the status of tasks assigned to Anoop",
            "How many tasks are assigned to me?",
            "How many tasks are in the Apollo launch project?",
        ] {
            assert!(
                lookup_without_stage1(message, message, false).is_some(),
                "{message}"
            );
        }
    }

    #[test]
    fn a_message_stage_one_must_still_be_asked_about_is_left_to_it() {
        // The answer to a clarifying question is read in the light of what was
        // asked, not by itself.
        let first = "How many tasks are assigned to Anoop?";
        assert_eq!(lookup_without_stage1(first, first, true), None);
        // A request that asks for a change, however it ends.
        for message in [
            "Could you add Harbour as a planning cycle?",
            "Tell me how many tasks are open and cancel the rest",
            "Assign the Plan the offsite task to Ingrid Solberg",
            "organize my design docs",
        ] {
            assert_eq!(
                lookup_without_stage1(message, message, false),
                None,
                "{message}"
            );
        }
        // A question that also asks for a change keeps its place with Stage 1,
        // which may split it, though the override would still read a query for
        // it as a lookup.
        for message in [
            "What is the status of the offsite task, and should we mark it done?",
            "How many tasks are open, and who should close the old ones?",
        ] {
            assert_eq!(
                lookup_without_stage1(message, message, false),
                None,
                "{message}"
            );
            assert!(asks_what_the_workspace_holds(message), "{message}");
        }
        // A suggestion, and a question about the assistant.
        for message in ["How about a task for that?", "Which skills do you have?"] {
            assert_eq!(
                lookup_without_stage1(message, message, false),
                None,
                "{message}"
            );
        }
        // A message that is not lookup-shaped, with turns ahead of it, is
        // decided on the blended view as before.
        assert_eq!(
            lookup_without_stage1(
                "Earlier we set up cycles.\nand who approved it",
                "and who approved it",
                false
            ),
            None
        );
    }

    #[test]
    fn a_lookup_is_retrieved_as_the_capability_then_the_topic() {
        assert_eq!(
            lookup_retrieval_query("the merge gate"),
            "find, look up, or search stored knowledge for the merge gate"
        );
    }

    #[test]
    fn the_system_lookup_searches_the_topic_and_reads_three_results() {
        let call = lookup_call("how invoices get approved", &[tool("search_semantic")])
            .expect("search_semantic is on the surface");
        assert_eq!(call.function_name, "search_semantic");
        let again = lookup_call("how invoices get approved", &[tool("search_semantic")])
            .expect("search_semantic is on the surface");
        assert_ne!(call.id, again.id, "each call carries its own id");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&call.arguments_json).unwrap(),
            serde_json::json!({"query": "how invoices get approved", "include_markdown": 3})
        );
    }

    #[test]
    fn the_system_lookup_calls_only_a_tool_the_surface_offers() {
        assert!(lookup_call("anything", &[tool("search_nodes"), tool("get_node")]).is_none());
        assert!(lookup_call("anything", &[]).is_none());
    }

    #[test]
    fn skill_names_render_as_one_list_with_where_to_answer_from() {
        let rendered = render_skill_names_for_prompt(&[
            "Node Creation".to_string(),
            "Research & Search".to_string(),
        ])
        .expect("names render");
        assert!(rendered.starts_with("YOUR SKILLS: Node Creation, Research & Search.\n"));
        assert!(
            rendered.contains("a search does not return them"),
            "must say a skill is not found by searching: {rendered}"
        );
    }

    #[test]
    fn no_skill_names_render_nothing() {
        // An empty list must not claim the agent has no skills.
        assert!(render_skill_names_for_prompt(&[]).is_none());
    }

    #[test]
    fn all_candidate_scores_includes_every_candidate_regardless_of_the_gate() {
        // Unlike `routed_skill_names`, a below-bar candidate must still
        // appear — this field exists specifically to show the scores the
        // gate filtered out, so a tiebreak or a low-scoring-with-no-
        // competitor situation is distinguishable from the log alone.
        let cands = vec![
            candidate("Research & Search", 0.9, &["search_nodes"]),
            candidate("Below The Bar", 0.01, &["search_nodes"]),
        ];
        assert_eq!(
            all_candidate_scores(&cands),
            "Research & Search=0.900, Below The Bar=0.010"
        );
    }

    #[test]
    fn all_candidate_scores_is_empty_when_retrieval_returned_nothing() {
        assert_eq!(all_candidate_scores(&[]), "");
    }

    #[test]
    fn rendered_candidates_carry_their_instruction_subtree() {
        let cands = vec![candidate("Schema Creation", 0.9, &["create_schema"])];
        let rendered = render_candidates_for_prompt(&cands).unwrap();
        assert!(rendered.contains("Schema Creation instructions"));
        assert!(rendered.contains("Purpose: Schema Creation description"));
    }

    #[test]
    fn with_stage2_clarify_adds_the_registered_tool_once() {
        let all = vec![tool("list_conflicts"), tool(ROUTE_CLARIFY_TOOL)];
        let names = |ts: &[ToolDefinition]| ts.iter().map(|t| t.name.clone()).collect::<Vec<_>>();

        let added = with_stage2_clarify(vec![tool("list_conflicts")], &all);
        assert_eq!(names(&added), ["list_conflicts", ROUTE_CLARIFY_TOOL]);

        // A skill that already whitelists it must not see it twice.
        let again = with_stage2_clarify(added, &all);
        assert_eq!(names(&again), ["list_conflicts", ROUTE_CLARIFY_TOOL]);

        // A registry without it adds nothing rather than inventing a def.
        let absent = with_stage2_clarify(vec![tool("list_conflicts")], &[tool("list_conflicts")]);
        assert_eq!(names(&absent), ["list_conflicts"]);
    }

    #[test]
    fn stage2_tools_are_scoped_to_eligible_candidate_whitelists() {
        let all = vec![
            tool("search_nodes"),
            tool("get_node"),
            tool("create_schema"),
            tool("delete_node"),
        ];
        let cands = vec![candidate("research", 0.9, &["search_nodes", "get_node"])];
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["search_nodes", "get_node"]);
        assert!(
            !names.contains(&"delete_node"),
            "a read-only skill must not put a destructive tool in reach"
        );
    }

    /// A tool shaped like `create_node`/`update_node` — a `field_values`
    /// object parameter alongside others — for exercising
    /// `declare_write_tool_fields` without depending on the real registry.
    fn write_tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: String::new(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "field_values": { "type": "object" }
                }
            }),
        }
    }

    fn schema_metadata_for(type_id: &str, fields: &[(&str, &str)]) -> serde_json::Value {
        use nodespace_core::ops::entity_types_block::{
            EntityFieldDescriptor, EntityTypeDescriptor,
        };
        json!([EntityTypeDescriptor {
            type_id: type_id.to_string(),
            name: Some(type_id.to_string()),
            fields: fields
                .iter()
                .map(|(name, field_type)| EntityFieldDescriptor {
                    name: name.to_string(),
                    field_type: field_type.to_string(),
                    item_type: None,
                    enum_values: Vec::new(),
                    required: false,
                    description: None,
                })
                .collect(),
            relationships: vec![],
            title_template: None,
        }
        .to_json()])
    }

    fn field_values_property_names(tool: &ToolDefinition) -> Vec<String> {
        tool.parameters_schema["properties"]["field_values"]["properties"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// The single-candidate case: its own retrieved schema declares the
    /// write tool's `field_values` fields. Calls `declare_write_tool_fields`
    /// directly, not through `stage2_tools` — the two are deliberately
    /// separate steps (see `declare_write_tool_fields`'s doc comment), and a
    /// production turn only reaches this one when `!routing_disabled`.
    #[test]
    fn declare_write_tool_fields_declares_from_the_sole_candidates_schema() {
        let mut c = candidate("Node Creation", 0.85, &["create_node"]);
        c.schema_metadata =
            schema_metadata_for("ticket", &[("status", "text"), ("assignee", "text")]);
        let declared = declare_write_tool_fields(&[c], vec![write_tool("create_node")]);
        let names = field_values_property_names(&declared[0]);
        assert!(names.contains(&"status".to_string()));
        assert!(names.contains(&"assignee".to_string()));
    }

    /// The distractor case `dev-schema-creation.toml` (packages/agent/goldens/)
    /// measures: a write tool whitelisted only by a LOWER-scoring candidate
    /// than the turn's actual top match must stay on the bare-object
    /// fallback, not gain declarations that would make the wrong tool easier
    /// to reach for.
    #[test]
    fn declare_write_tool_fields_leaves_a_lower_scored_candidates_tool_bare() {
        let mut top = candidate("Schema Creation", 0.9, &["create_schema"]);
        top.schema_metadata = schema_metadata_for("ticket", &[("status", "text")]);
        let mut distractor = candidate("Node Creation", 0.5, &["create_node"]);
        distractor.schema_metadata = schema_metadata_for("ticket", &[("status", "text")]);

        let declared = declare_write_tool_fields(
            &[top, distractor],
            vec![write_tool("create_schema"), write_tool("create_node")],
        );
        let create_node = declared
            .iter()
            .find(|t| t.name == "create_node")
            .expect("create_node must still be present in the input list");
        assert!(
            field_values_property_names(create_node).is_empty(),
            "the distractor's tool must not receive field declarations"
        );
    }

    /// The documented trade-off from `declare_write_tool_fields`'s doc
    /// comment, pinned rather than left as an untested claim: two
    /// candidates that whitelist two DIFFERENT tools (not competing for the
    /// same tool, unlike the distractor case above) still leave the
    /// lower-scored candidate's tool undeclared, because the selection is
    /// the turn's GLOBAL top score, not a per-tool one. This is deliberate
    /// (see the doc comment for why the distractor case requires it), but
    /// it means a genuinely compound turn — both tools legitimately wanted
    /// — only gets one of them declared. Falls back to the bare-object
    /// shape for the other, not a regression relative to production before
    /// per-candidate field declaration existed, just an unrealized
    /// improvement: per-skill retrieval scoping (see the doc comment above)
    /// would let both tools' top candidates get their fields declared
    /// independently instead of only the turn's single global top scorer.
    #[test]
    fn declare_write_tool_fields_does_not_declare_a_non_top_scoring_but_uncontested_tool() {
        let mut top = candidate("Relationship Management", 0.9, &["create_relationship"]);
        top.schema_metadata = schema_metadata_for("adr", &[("supersedes", "text")]);
        let mut other = candidate("Graph Editing", 0.6, &["update_node"]);
        other.schema_metadata = schema_metadata_for("ticket", &[("status", "text")]);

        let declared = declare_write_tool_fields(
            &[top, other],
            vec![write_tool("create_relationship"), write_tool("update_node")],
        );
        let update_node = declared
            .iter()
            .find(|t| t.name == "update_node")
            .expect("update_node must still be present in the input list");
        assert!(
            field_values_property_names(update_node).is_empty(),
            "documented trade-off: a lower-scored candidate's own, uncontested tool still \
             stays undeclared under the global-max rule — if this now fails because the rule \
             changed to a per-tool max, re-verify declare_write_tool_fields_leaves_a_lower_scored_candidates_tool_bare \
             (the distractor case) still passes, since the two tests pull the rule in opposite directions"
        );
    }

    /// A zero-tool candidate must not raise the bar that decides whose
    /// descriptors are declared. It whitelists no tool, so it can never be
    /// the match that contributes one — letting it set `max_score` only ever
    /// silenced candidates that could.
    ///
    /// This is the `stage2_permitted_names` defect in its sibling: a
    /// schema-typed hit is pinned by the lexical backstop above any
    /// cosine-derived score and clears the gate unconditionally at the read
    /// rung, so before the fix it stripped declarations from every write
    /// tool on exactly the turns where the user named a schema.
    #[test]
    fn declare_write_tool_fields_ignores_a_higher_scoring_zero_tool_candidate() {
        let schema_hit = candidate("Meeting Note", 1.0, &[]);
        let mut skill = candidate("Node Creation", 0.7, &["create_node"]);
        skill.schema_metadata = schema_metadata_for("ticket", &[("status", "text")]);

        let declared =
            declare_write_tool_fields(&[schema_hit, skill], vec![write_tool("create_node")]);
        assert!(
            field_values_property_names(&declared[0]).contains(&"status".to_string()),
            "a tool-bearing candidate that tops every other tool-bearing candidate must still \
             have its fields declared, whatever a tool-less candidate scored"
        );
    }

    /// The degenerate shape the tool-bearing filter introduces: with no
    /// tool-bearing candidate at all, `max_score` folds to its
    /// `f32::NEG_INFINITY` seed, which `c.score >= max_score` admits for
    /// anything. Safe, but via the *second* conjunct rather than the first —
    /// a zero-tool candidate never matches `c.tools.iter().any(...)`, so
    /// nothing is declared.
    /// Pinned because the first conjunct silently stops carrying the weight
    /// here, and a later edit to the second one could quietly start
    /// fabricating declarations from candidates that whitelist nothing.
    #[test]
    fn declare_write_tool_fields_declares_nothing_when_every_candidate_is_tool_less() {
        let mut a = candidate("Meeting Note", 1.0, &[]);
        a.schema_metadata = schema_metadata_for("ticket", &[("status", "text")]);
        let mut b = candidate("Sprint", 0.9, &[]);
        b.schema_metadata = schema_metadata_for("adr", &[("supersedes", "text")]);

        let declared = declare_write_tool_fields(&[a, b], vec![write_tool("create_node")]);
        assert!(
            field_values_property_names(&declared[0]).is_empty(),
            "candidates whitelisting no tool must not have their schemas declared onto one"
        );
    }

    /// Two candidates tied at the top score both whitelisting the same tool:
    /// their schemas are unioned rather than one arbitrarily winning — the
    /// snapshot-gate fixture (`prompt_assembly_snapshot.rs`) scores "Node
    /// Creation" and "Schema Creation" identically on purpose.
    #[test]
    fn declare_write_tool_fields_unions_tied_top_scoring_candidates() {
        let mut a = candidate("A", 0.85, &["create_node"]);
        a.schema_metadata = schema_metadata_for("ticket", &[("status", "text")]);
        let mut b = candidate("B", 0.85, &["create_node"]);
        b.schema_metadata = schema_metadata_for("adr", &[("supersedes", "text")]);

        let declared = declare_write_tool_fields(&[a, b], vec![write_tool("create_node")]);
        let names = field_values_property_names(&declared[0]);
        assert!(names.contains(&"status".to_string()));
        assert!(names.contains(&"supersedes".to_string()));
    }

    /// No cleared candidate must leave every tool's `field_values` on the
    /// static bare-object fallback — there is no retrieved schema to declare
    /// from, and the function must not panic or fabricate a declaration on
    /// an empty candidate list (this exercises `declare_write_tool_fields`
    /// directly with `&[]`, unlike `stage2_tools`'s own fail-open path,
    /// which never reaches this function at all — see
    /// `an_ineligible_candidate_does_not_widen_the_tool_surface` and
    /// neighbouring tests below for `stage2_tools`'s fail-open behaviour).
    #[test]
    fn declare_write_tool_fields_is_a_no_op_with_no_cleared_candidates() {
        let declared =
            declare_write_tool_fields(&[], vec![write_tool("create_node"), tool("search_nodes")]);
        let create_node = declared
            .iter()
            .find(|t| t.name == "create_node")
            .expect("create_node must still be present in the input list");
        assert!(field_values_property_names(create_node).is_empty());
    }

    /// `agent_loop.rs` gates this function behind `!session.routing_disabled`
    /// the same way it gates `candidate_block` prompt injection — this pins
    /// that `stage2_tools` itself never calls it, so a caller that forgets
    /// the gate cannot accidentally get it "for free" from tool scoping.
    #[test]
    fn stage2_tools_alone_never_declares_field_values() {
        let mut c = candidate("Node Creation", 0.85, &["create_node"]);
        c.schema_metadata = schema_metadata_for("ticket", &[("status", "text")]);
        let scoped = stage2_tools(&[c], &[write_tool("create_node")]);
        assert!(
            field_values_property_names(&scoped[0]).is_empty(),
            "stage2_tools must not itself declare field_values — that is declare_write_tool_fields's job, gated separately by the caller"
        );
    }

    #[test]
    fn an_ineligible_candidate_does_not_widen_the_tool_surface() {
        let all = vec![tool("search_nodes"), tool("delete_node")];
        // Deletion is mutating, so 0.2 is below its bar though above the read bar.
        let cands = vec![
            candidate("research", 0.9, &["search_nodes"]),
            candidate("deletion", 0.2, &["delete_node"]),
        ];
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["search_nodes"]);
    }

    #[test]
    fn empty_retrieval_falls_back_to_the_full_tool_surface() {
        let all = vec![tool("search_nodes"), tool("create_schema")];
        assert_eq!(stage2_tools(&[], &all).len(), 2);
    }

    #[test]
    fn whitelist_naming_only_unregistered_tools_fails_open() {
        let all = vec![tool("search_nodes")];
        let cands = vec![candidate("ghost", 0.9, &["tool_that_does_not_exist"])];
        assert_eq!(
            stage2_tools(&cands, &all).len(),
            1,
            "stranding the model with zero tools is worse than a wide surface"
        );
    }

    #[test]
    fn fail_open_on_empty_retrieval_excludes_resolve_query() {
        // No candidates at all — the emptiest fail-open case. resolve_query's
        // required node_type parameter depends on the EXISTING SCHEMAS
        // block, which only renders alongside a scoped whitelist; handing the
        // tool over here would strand the model with an instruction ("copy
        // the id from the EXISTING SCHEMAS block") pointing at nothing.
        let all = vec![
            tool("search_nodes"),
            tool("resolve_query"),
            tool("get_node"),
        ];
        let scoped = stage2_tools(&[], &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert!(!names.contains(&"resolve_query"));
        assert!(names.contains(&"search_nodes"));
        assert!(names.contains(&"get_node"));
    }

    #[test]
    fn a_graph_editing_candidate_below_its_mutating_bar_fails_open_without_resolve_query() {
        // The regression case to pin explicitly: a Graph Editing
        // candidate scoring in [READ_SKILL_SCORE_BAR, MUTATING_SKILL_SCORE_BAR)
        // — below the bar its own blast radius requires, but above the
        // read-only bar. It must not clear the gate, and the fail-open
        // surface it falls through to must still exclude resolve_query.
        let all = vec![
            tool("search_nodes"),
            tool("resolve_query"),
            tool("update_node"),
        ];
        let cands = vec![candidate(
            "Graph Editing",
            0.2,
            &["update_node", "search_nodes", "resolve_query"],
        )];
        assert!(
            (READ_SKILL_SCORE_BAR..MUTATING_SKILL_SCORE_BAR).contains(&0.2),
            "fixture score must sit in the gap this test targets"
        );
        assert!(!clears_score_gate(&cands[0]));

        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert!(!names.contains(&"resolve_query"));
        // And the prompt block that would justify offering it is absent too.
        assert!(render_candidates_for_prompt(&cands).is_none());
    }

    #[test]
    fn a_graph_editing_candidate_that_clears_its_bar_offers_resolve_query_with_its_guidance() {
        // The positive case: when Graph Editing genuinely clears the mutating
        // bar, resolve_query is offered — and the same eligibility filter
        // that scopes stage2_tools also renders the EXISTING SCHEMAS
        // block resolve_query's description depends on, so the tool never
        // reaches the model without its guidance.
        let all = vec![
            tool("search_nodes"),
            tool("resolve_query"),
            tool("update_node"),
        ];
        let mut c = candidate(
            "Graph Editing",
            0.9,
            &["update_node", "search_nodes", "resolve_query"],
        );
        c.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);

        let scoped = stage2_tools(&[c.clone()], &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"resolve_query"));

        let rendered =
            render_candidates_for_prompt(&[c]).expect("cleared candidate renders a block");
        assert!(rendered.contains("EXISTING SCHEMAS"));
    }

    #[test]
    fn whitelist_naming_only_unregistered_tools_still_excludes_resolve_query_on_fail_open() {
        // The other fail-open branch: a whitelist that resolves to nothing
        // registered. Falls through to the same guidance-free surface, so the
        // exclusion must hold here too, not just on empty retrieval.
        let all = vec![tool("search_nodes"), tool("resolve_query")];
        let cands = vec![candidate("ghost", 0.9, &["tool_that_does_not_exist"])];
        let scoped = stage2_tools(&cands, &all);
        let names: Vec<&str> = scoped.iter().map(|t| t.name.as_str()).collect();
        assert!(!names.contains(&"resolve_query"));
        assert!(names.contains(&"search_nodes"));
    }

    /// A workspace context carrying a rendered entity-types block, as
    /// `context_ops::build_workspace_context` produces it.
    fn workspace_with_block() -> String {
        format!("Collections: none\n{EXISTING_SCHEMAS_HEADER}\n- invoice (amount, status)\n")
    }

    #[test]
    fn tools_with_available_guidance_requires_a_rendered_entity_types_block() {
        // A candidate clearing the gate but with empty schema_metadata (no
        // typed entities) whitelists resolve_query yet renders no entity-
        // types sub-block for it — render_candidates_for_prompt's header text
        // alone would make `candidate_block` `Some`, but that's not the same
        // as resolve_query having guidance available. With no workspace block
        // either, neither site supplies it.
        let cands = vec![candidate("Graph Editing", 0.9, &["resolve_query"])];
        assert!(tools_with_available_guidance(&cands, false, "").is_empty());
    }

    #[test]
    fn tools_with_available_guidance_includes_a_tool_whose_candidate_renders_real_entity_types() {
        let mut c = candidate("Graph Editing", 0.9, &["resolve_query"]);
        c.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);
        let cands = vec![c];
        let available = tools_with_available_guidance(&cands, false, "");
        assert!(available.contains("resolve_query"));
    }

    #[test]
    fn tools_with_available_guidance_is_empty_when_rendering_is_disabled() {
        // render_disabled mirrors session.routing_disabled: even a candidate
        // with real schema_metadata contributes nothing once injection is
        // suppressed for this turn — absent a workspace block, which is a
        // separate site that flag says nothing about.
        let mut c = candidate("Graph Editing", 0.9, &["resolve_query"]);
        c.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);
        let cands = vec![c];
        assert!(tools_with_available_guidance(&cands, true, "").is_empty());
    }

    #[test]
    fn tools_with_available_guidance_excludes_a_candidate_below_its_score_bar() {
        // Real schema_metadata doesn't matter if the candidate never clears
        // the gate in the first place. resolve_query alone is a read tool
        // (READ_SKILL_SCORE_BAR = 0.15), so the fixture score must sit below
        // that, not just below the mutating bar.
        let mut c = candidate("Graph Editing", 0.01, &["resolve_query"]);
        c.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);
        let cands = vec![c];
        assert!(!clears_score_gate(&cands[0]));
        assert!(tools_with_available_guidance(&cands, false, "").is_empty());
    }

    #[test]
    fn a_workspace_entity_types_block_supplies_guidance_a_candidate_lacks() {
        // The reachability bug this gate had: Graph Editing whitelists
        // resolve_query but links to no schema, so `skill_ops` falls
        // back to "all non-core schemas" — empty in a workspace whose custom
        // schemas didn't match, leaving `schema_metadata` empty even though
        // the resident workspace context did carry the block. The tool's
        // required `node_type` is answerable from that block, so withholding
        // it here stranded the model with no way to resolve an indirect
        // target.
        let cands = vec![candidate("Graph Editing", 0.9, &["resolve_query"])];
        assert!(
            tools_with_available_guidance(&cands, false, "").is_empty(),
            "no block at either site: still withheld"
        );
        let available = tools_with_available_guidance(&cands, false, &workspace_with_block());
        assert!(
            available.contains("resolve_query"),
            "workspace context carries the block, so the required parameter is answerable"
        );
    }

    #[test]
    fn a_workspace_block_does_not_rescue_a_candidate_below_its_score_bar() {
        // The workspace block makes the *parameter* answerable; it does not
        // make an unmatched skill's tools eligible. Routing's trust boundary
        // (ADR-038) still decides which skills may act.
        let cands = vec![candidate("Graph Editing", 0.01, &["resolve_query"])];
        assert!(!clears_score_gate(&cands[0]));
        assert!(
            tools_with_available_guidance(&cands, false, &workspace_with_block()).is_empty(),
            "score gate still governs eligibility"
        );
    }

    #[test]
    fn a_workspace_block_survives_candidate_injection_being_disabled() {
        // `routing_disabled` exists because injecting the *candidate* block
        // suppresses tool-calling on some served models. The resident
        // workspace block is present regardless of that flag, so the tool's
        // required parameter is still answerable and the tool stays offered.
        let cands = vec![candidate("Graph Editing", 0.9, &["resolve_query"])];
        let available = tools_with_available_guidance(&cands, true, &workspace_with_block());
        assert!(available.contains("resolve_query"));
    }

    #[test]
    fn a_workspace_block_without_the_shared_heading_does_not_count() {
        // Matching is on the shared heading constant, not on any schema-ish
        // prose: a workspace context listing collections and playbooks but no
        // entity types leaves the required parameter unanswerable.
        let cands = vec![candidate("Graph Editing", 0.9, &["resolve_query"])];
        let no_block = "Collections: Invoices, Venues\nActive playbooks: none\n";
        assert!(tools_with_available_guidance(&cands, false, no_block).is_empty());
    }

    #[test]
    fn a_heading_with_no_type_listed_under_it_does_not_count() {
        // `context_ops`'s renderer pushes the heading, then breaks out of its
        // per-schema loop once the character budget is spent — a budget
        // exhausted by the very first type line leaves the heading behind with
        // nothing under it. Matching the heading alone would offer the tool
        // while its required `node_type` pointed at an empty list, which is
        // the strand this gate exists to prevent.
        let cands = vec![candidate("Graph Editing", 0.9, &["resolve_query"])];
        let truncated = format!("COLLECTIONS: Invoices\n\n{EXISTING_SCHEMAS_HEADER}\n");
        assert!(tools_with_available_guidance(&cands, false, &truncated).is_empty());
    }

    #[test]
    fn a_heading_followed_by_prose_rather_than_a_type_line_does_not_count() {
        // Guards the shape of the check itself: both renderers emit `- <id>`
        // lines, so anything else under the heading is not a type listing.
        let cands = vec![candidate("Graph Editing", 0.9, &["resolve_query"])];
        let prose = format!("{EXISTING_SCHEMAS_HEADER}\n(none recorded yet)\n");
        assert!(tools_with_available_guidance(&cands, false, &prose).is_empty());
    }

    #[test]
    fn a_malformed_metadata_entry_does_not_discard_the_others() {
        let mut c = candidate("Node Creation", 0.9, &["create_node"]);
        c.schema_metadata = json!([
            {"fields": [{"name": "orphan", "type": "text"}]},
            {"type_id": "task", "fields": [{"name": "title", "type": "text"}]}
        ]);
        let rendered = render_candidates_for_prompt(&[c]).unwrap();
        assert!(
            rendered.contains("- task -> title: text"),
            "an entry missing type_id must not take the valid ones with it: {rendered}"
        );
    }

    #[test]
    fn schema_metadata_marks_required_and_renders_title_template() {
        let mut c = candidate("Node Creation", 0.9, &["create_node"]);
        c.schema_metadata = json!([{
            "type_id": "invoice",
            "title_template": "{reference} - {amount}",
            "fields": [
                {"name": "reference", "type": "text"},
                {"name": "amount", "type": "number", "required": true}
            ]
        }]);
        let rendered = render_candidates_for_prompt(&[c]).unwrap();
        // Same notation the workspace-context block uses; both land in one prompt.
        assert!(
            rendered.contains("- invoice -> reference: text; amount: number, required"),
            "got: {rendered}"
        );
        // create_node's description promises the template is shown here.
        assert!(
            rendered.contains("[title_template: {reference} - {amount}]"),
            "got: {rendered}"
        );
    }

    #[test]
    fn a_zero_field_type_renders_without_a_dangling_separator() {
        let mut c = candidate("Node Creation", 0.9, &["create_node"]);
        c.schema_metadata = json!([
            {"type_id": "marker", "fields": []},
            {"type_id": "invoice", "fields": [{"name": "amount", "type": "number"}]}
        ]);
        let rendered = render_candidates_for_prompt(&[c]).unwrap();
        // No trailing ": " promising a field list that never arrives.
        assert!(rendered.contains("- marker\n"), "got: {rendered}");
        assert!(!rendered.contains("- marker:"), "got: {rendered}");
        // The populated form is unaffected.
        assert!(
            rendered.contains("- invoice -> amount: number"),
            "got: {rendered}"
        );
    }

    #[test]
    fn metadata_with_no_usable_entries_renders_no_section() {
        let mut c = candidate("Node Creation", 0.9, &["create_node"]);
        c.schema_metadata = json!([{"fields": []}]);
        let rendered = render_candidates_for_prompt(&[c]).unwrap();
        assert!(!rendered.contains("EXISTING SCHEMAS"));
    }

    /// This site's heading must be the exact shared constant, not an
    /// independently-worded copy — see EXISTING_SCHEMAS_HEADER's doc
    /// comment (two independently-maintained copies of this heading,
    /// one carrying an anti-copy clause and the other not, let contamination
    /// persist after the first was fixed).
    #[test]
    fn schema_metadata_section_uses_the_shared_header() {
        let mut c = candidate("Node Creation", 0.9, &["create_node"]);
        c.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);
        let rendered = render_candidates_for_prompt(&[c]).unwrap();
        assert!(
            rendered.contains(EXISTING_SCHEMAS_HEADER),
            "got: {rendered}"
        );
    }

    #[test]
    fn schema_metadata_renders_enum_values() {
        let mut c = candidate("Node Creation", 0.9, &["create_node"]);
        c.schema_metadata = json!([{
            "type_id": "task",
            "fields": [
                {"name": "title", "type": "text"},
                {"name": "status", "type": "enum", "enum_values": ["todo", "done"]}
            ]
        }]);
        let rendered = render_candidates_for_prompt(&[c]).unwrap();
        assert!(rendered.contains("- task -> title: text; status: enum {todo, done}"));
    }

    /// Every eligible candidate carries its own copy of the entity block, so
    /// one Stage-2 prompt repeats it `RETRIEVAL_TOP_K` times — plus once more
    /// from the workspace-context path, which `agent_loop` concatenates into
    /// the same prompt under the same heading.
    ///
    /// Measured 2026-07-31 for the duplication question: **4 copies
    /// per prompt** (3 routing + 1 workspace context), costing ~141 redundant
    /// tokens on a 2-schema workspace and scaling with schema count. The copies
    /// are identical rather than differently scoped, because the built-in
    /// skills that write records link to no schema: their rows of
    /// `skill_pipeline::skill_seeds()` have an empty `applies_to`, so each takes
    /// the same fallback.
    ///
    /// The assertion here is the invariant behind that measurement — one copy
    /// per eligible candidate — not the token figure, which is a dated finding
    /// rather than a target to hold constant.
    #[test]
    fn every_eligible_candidate_carries_its_own_entity_block() {
        let meta = json!([
            {
                "type_id": "invoice",
                "name": "Invoice",
                "fields": [
                    {"name": "reference", "type": "text"},
                    {"name": "amount", "type": "number", "required": true},
                    {"name": "status", "type": "enum", "enum_values": ["draft", "sent", "paid"]}
                ],
                "title_template": "{reference}"
            },
            {
                "type_id": "customer",
                "name": "Customer",
                "fields": [
                    {"name": "name", "type": "text", "required": true},
                    {"name": "email", "type": "text"}
                ]
            }
        ]);

        // All RETRIEVAL_TOP_K candidates eligible, each carrying the same
        // scoped schemas — the shape that produces the most copies.
        let candidates: Vec<SkillCandidate> = ["Node Creation", "Graph Editing", "Organization"]
            .iter()
            .map(|n| {
                let mut c = candidate(n, 0.9, &["create_node"]);
                c.schema_metadata = meta.clone();
                c
            })
            .collect();
        assert_eq!(candidates.len(), RETRIEVAL_TOP_K);

        let block = render_candidates_for_prompt(&candidates).expect("all are eligible");

        assert_eq!(
            block.matches("EXISTING SCHEMAS").count(),
            RETRIEVAL_TOP_K,
            "each eligible candidate carries its own copy of the entity block"
        );
    }

    /// Production `schema_metadata` carries a display `name` alongside the id,
    /// and the block must then read exactly as the workspace-context one does —
    /// `- id "Name" -> fields`. Both are concatenated under a single heading,
    /// so a type described two ways there reads to the model as two types.
    ///
    /// The other fixtures in this module omit `name`, which is why this case
    /// needs its own test: the format the agent actually ships would otherwise
    /// go unasserted.
    #[test]
    fn a_named_type_renders_in_the_workspace_context_format() {
        let mut c = candidate("Node Creation", 0.9, &["create_node"]);
        c.schema_metadata = json!([{
            "type_id": "invoice",
            "name": "Invoice",
            "fields": [
                {"name": "amount", "type": "number", "required": true}
            ],
            "title_template": "{reference}"
        }]);
        let rendered = render_candidates_for_prompt(&[c]).unwrap();
        assert!(
            rendered.contains(
                "- invoice \"Invoice\" -> amount: number, required [title_template: {reference}]"
            ),
            "named type must render as `- id \"Name\" -> fields`, got: {rendered}"
        );
    }

    /// A candidate carrying `types` as its linked schemas.
    fn linked(name: &str, score: f32, tools: &[&str], types: &[&str]) -> SkillCandidate {
        let mut c = candidate(name, score, tools);
        c.schema_metadata = json!(types
            .iter()
            .map(|id| json!({"type_id": id, "fields": []}))
            .collect::<Vec<_>>());
        c.schemas_linked = true;
        c
    }

    #[test]
    fn offered_types_are_the_union_of_every_linked_candidates_schemas() {
        // `issue` is linked by both skills and offered once; a subtype arrives
        // in the metadata like any other linked type.
        let candidates = [
            linked("Triage", 0.9, &["update_node"], &["issue", "bug"]),
            linked("Planning", 0.8, &["create_node"], &["task", "issue"]),
        ];
        assert_eq!(
            offered_types(&candidates),
            Some(vec![
                "issue".to_string(),
                "bug".to_string(),
                "task".to_string()
            ])
        );
    }

    #[test]
    fn one_unlinked_tool_bearing_candidate_leaves_the_turn_without_a_set() {
        // Node Creation carries the fallback for a skill that links to nothing:
        // the type the query named. Its tools may act on any type.
        let mut unlinked = candidate("Node Creation", 0.8, &["create_node"]);
        unlinked.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);
        let candidates = [
            linked("Triage", 0.9, &["update_node"], &["issue"]),
            unlinked,
        ];
        assert_eq!(offered_types(&candidates), None);
    }

    #[test]
    fn an_unrouted_turn_has_no_offered_set() {
        assert_eq!(offered_types(&[]), None);
    }

    /// A candidate below its score bar is not on the turn: an unlinked one
    /// does not leave the turn open, and a linked one adds no type.
    #[test]
    fn a_candidate_below_its_bar_has_no_say_in_the_offered_set() {
        let below_bar_unlinked = candidate("Node Creation", 0.05, &["create_node"]);
        let below_bar_linked = linked("Planning", 0.05, &["create_node"], &["task"]);
        let candidates = [
            linked("Triage", 0.9, &["update_node"], &["issue"]),
            below_bar_unlinked,
            below_bar_linked,
        ];
        assert_eq!(offered_types(&candidates), Some(vec!["issue".to_string()]));
    }

    /// A schema-typed retrieval hit whitelists no tool, so it cannot act: being
    /// unlinked, it does not leave the turn open, and alone it makes no set.
    /// Its type is listed in the candidate block, though — it is how a type
    /// the request names outright gets there — so a held turn offers it.
    #[test]
    fn a_tool_less_candidate_adds_its_type_but_cannot_open_or_make_the_set() {
        let mut schema_hit = candidate("Invoice", 1.0, &[]);
        schema_hit.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);

        let with_a_linked_skill = [
            schema_hit.clone(),
            linked("Triage", 0.9, &["update_node"], &["issue"]),
        ];
        assert_eq!(
            offered_types(&with_a_linked_skill),
            Some(vec!["invoice".to_string(), "issue".to_string()])
        );
        assert_eq!(offered_types(&[schema_hit]), None);
    }

    /// The enforced set and the candidate block are read from the same
    /// candidates: a held turn offers a type exactly when the block lists it.
    #[test]
    fn the_offered_set_is_exactly_the_types_the_candidate_block_lists() {
        let mut schema_hit = candidate("Invoice", 1.0, &[]);
        schema_hit.schema_metadata = json!([{"type_id": "invoice", "fields": []}]);
        let candidates = [
            schema_hit,
            linked("Triage", 0.9, &["update_node"], &["issue", "bug"]),
            linked("Planning", 0.8, &["create_node"], &["task", "issue"]),
            // Below its bar: neither rendered nor offered.
            linked("Archiving", 0.05, &["delete_node"], &["archive"]),
        ];

        let block = render_candidates_for_prompt(&candidates).unwrap();
        let listed: Vec<&str> = block
            .lines()
            .filter_map(|l| l.strip_prefix("- "))
            .map(|l| l.split_whitespace().next().unwrap())
            .collect();
        let mut listed_once: Vec<&str> = Vec::new();
        for id in listed {
            if !listed_once.contains(&id) {
                listed_once.push(id);
            }
        }

        assert_eq!(offered_types(&candidates).unwrap(), listed_once);
        assert_eq!(listed_once, ["invoice", "issue", "bug", "task"]);
    }

    fn pinned(mut candidate: SkillCandidate) -> SkillCandidate {
        candidate.pinned = true;
        candidate.score = 0.0;
        candidate
    }

    fn no_scores() -> std::collections::HashMap<String, f32> {
        std::collections::HashMap::new()
    }

    /// A pinned skill retrieval did not return joins the candidates, and is
    /// rendered and offered with no score to its name.
    #[test]
    fn a_pinned_skill_is_a_candidate_beside_what_retrieval_selected() {
        let selected = vec![candidate("research", 0.9, &["search_nodes"])];
        let authoring = pinned(linked("authoring", 0.0, &["update_play"], &["play"]));

        let candidates =
            with_pinned_skills(selected, std::slice::from_ref(&authoring), &no_scores());

        assert_eq!(names(&candidates), ["research", "authoring"]);
        assert!(clears_score_gate(&candidates[1]));
        let rendered = render_candidates_for_prompt(&candidates).expect("both are eligible");
        assert!(rendered.contains("authoring instructions"), "{rendered}");
        assert!(rendered.contains("play"), "{rendered}");
        let permitted = stage2_permitted_names(&candidates);
        assert!(permitted.contains("update_play") && permitted.contains("search_nodes"));
    }

    /// The same skill, unpinned and with no score, is not a candidate: the
    /// pin is what clears the gate.
    #[test]
    fn an_unpinned_skill_with_no_score_does_not_clear_the_gate() {
        assert!(!clears_score_gate(&linked(
            "authoring",
            0.0,
            &["update_play"],
            &["play"]
        )));
    }

    /// Retrieval found the pinned skill too: it appears once, with the score
    /// retrieval gave it, marked pinned.
    #[test]
    fn a_pinned_skill_retrieval_also_selected_is_not_repeated() {
        let selected = vec![
            candidate("research", 0.9, &["search_nodes"]),
            linked("authoring", 0.2, &["update_play"], &["play"]),
        ];
        let authoring = pinned(selected[1].clone());

        let candidates = with_pinned_skills(selected, &[authoring], &no_scores());

        assert_eq!(names(&candidates), ["research", "authoring"]);
        assert_eq!(candidates[1].score, 0.2);
        // 0.2 is below a write skill's bar; the pin still makes it eligible.
        assert!(candidates[1].pinned && clears_score_gate(&candidates[1]));
    }

    /// A pinned skill retrieval ranked but did not select keeps that score,
    /// so it leads the turn only when it outscored the others.
    #[test]
    fn a_pinned_skill_keeps_the_score_retrieval_gave_it() {
        let selected = vec![candidate("research", 0.6, &["search_nodes"])];
        let authoring = pinned(linked("authoring", 0.0, &["update_play"], &["play"]));
        let scores = std::collections::HashMap::from([(authoring.id.clone(), 0.8)]);

        let candidates = with_pinned_skills(selected, &[authoring], &scores);

        assert_eq!(candidates[1].score, 0.8);
        assert_eq!(
            leading_tool_bearing_candidate(&candidates).map(|c| c.name.as_str()),
            Some("authoring")
        );
    }

    /// A chat that pins nothing gets exactly what retrieval selected.
    #[test]
    fn no_pinned_skill_leaves_the_candidates_as_they_were() {
        let selected = vec![
            candidate("research", 0.9, &["search_nodes"]),
            candidate("weak", 0.01, &["update_node"]),
        ];
        let candidates = with_pinned_skills(selected.clone(), &[], &no_scores());

        assert_eq!(names(&candidates), names(&selected));
        assert!(candidates.iter().all(|c| !c.pinned));
        assert!(!clears_score_gate(&candidates[1]));
    }

    #[test]
    fn a_message_leans_on_the_last_one_when_it_is_short_or_points_back() {
        for leaning in [
            "Change when it runs",
            "the second one",
            "yes, that",
            "change it",
            "Tuesday",
            "the client ones?",
            "Remove them",
            "mark the last one as done",
            "OK",
        ] {
            assert!(leans_on_the_last_message(leaning), "{leaning}");
        }
        for standing in [
            "add a task for the launch review",
            "find what I wrote about rate limiting",
            "how do we onboard a new reviewer?",
            "set up postmortems with a severity",
            // One word past the longest message a pointing-back word makes a
            // reply of ("mark the last one as done" leans).
            "mark the last one as done today",
            // Long enough to name its own subject: "that one" points inside it.
            "Also the search indexer, that one's twenty-one days",
            "make sure that the invoice for Acme is sent",
            "   ",
        ] {
            assert!(!leans_on_the_last_message(standing), "{standing}");
        }
    }

    #[test]
    fn an_offered_option_matches_as_picked_or_retyped() {
        let options = vec!["Explain this play".to_string(), "Add a rule".to_string()];
        assert!(is_offered_option("Explain this play", &options));
        assert!(is_offered_option("  add a rule. ", &options));
        assert!(!is_offered_option(
            "Add a rule that closes parents",
            &options
        ));
        assert!(!is_offered_option("", &options));
        assert!(!is_offered_option("Add a rule", &[]));
    }

    /// An option that asks to be told something is a lookup, so its turn has
    /// no write tools; one that asks for a change is a query in its words.
    #[test]
    fn an_offered_option_is_a_lookup_only_when_it_asks_to_be_told() {
        assert_eq!(
            decision_for_an_offered_option(" Explain this play "),
            RouteDecision::Lookup("Explain this play".to_string())
        );
        for change in [
            "Change when it runs",
            "Change a condition",
            "Change an action",
            "Add a rule",
            "Remove a rule",
            "Show me, then remove the last rule",
        ] {
            assert_eq!(
                decision_for_an_offered_option(change),
                RouteDecision::Query(change.to_string()),
                "{change}"
            );
        }
    }

    /// A question typed in a pinned chat is a lookup of the message; a request
    /// that names a change, however it is phrased, keeps the ordinary route
    /// and with it the write tools.
    #[test]
    fn a_question_in_a_pinned_chat_is_a_lookup() {
        for question in [
            "Does this type extend another type?",
            "Explain this type",
            "what does this field mean",
            "Which values does status take?",
            "Is the owner field required?",
        ] {
            assert_eq!(
                decision_for_a_question_in_a_pinned_chat(question),
                Some(RouteDecision::Lookup(question.to_string())),
                "{question}"
            );
        }
    }

    #[test]
    fn a_change_request_in_a_pinned_chat_keeps_the_ordinary_route() {
        for other in [
            "Add a field called owner",
            "Can you remove the due date field?",
            "Show me the type, then rename a field",
            "owner should be a person",
            "What about adding a field for the owner?",
            "Can I get an owner field added?",
            "Could you extend project instead?",
            "Please convert status to a list?",
            "What if we drop the due date?",
            "Why not apply that to every task?",
            "Go ahead and add it?",
            "Sure, can you apply that?",
            "Would you rename it?",
            "Can you make it required?",
            "Wie fuege ich ein Feld hinzu?",
            "Kannst du ein Feld hinzufuegen?",
            "What about removing the field?",
            "Which field should be dropped?",
            "Do it",
            "Do that now",
            "Do the change",
            "How about renaming the status field?",
        ] {
            assert_eq!(
                decision_for_a_question_in_a_pinned_chat(other),
                None,
                "{other}"
            );
        }
    }

    /// Inflection stemming cuts by characters: multibyte words, doubled or
    /// not, never panic, and a change verb after them is still found.
    #[test]
    fn a_pinned_chat_question_with_multibyte_words_does_not_panic() {
        for message in [
            "What \u{1041}ed",
            "What \u{1041}ing",
            "What \u{1041}\u{1041}ing",
            "Why \u{00e9}\u{00e9}ed",
            "Which \u{1041}\u{1041}ed fields",
        ] {
            let _ = decision_for_a_question_in_a_pinned_chat(message);
        }
        assert_eq!(
            decision_for_a_question_in_a_pinned_chat("What \u{1041}\u{1041}ing and dropping it?"),
            None
        );
    }

    /// The lookup a pinned question makes offers the pinned skill's read tools
    /// and none of its write tools, and the skill leads the other candidates.
    #[test]
    fn a_pinned_question_leads_with_the_pinned_skill_and_reads_only() {
        let mut type_skill =
            candidate("type", 0.60, &["get_node", "update_schema", "search_nodes"]);
        type_skill.pinned = true;
        let others = [
            candidate("relationships", 0.91, &["create_relationship", "get_node"]),
            candidate("organization", 0.88, &["update_node"]),
        ];
        let mut all = others.to_vec();
        all.push(type_skill);
        let led = led_by_pinned_skills(all);
        assert_eq!(led[0].name, "type");
        let kept = read_only_candidates(led, false);
        let tools: Vec<&str> = kept
            .iter()
            .flat_map(|c| c.tools.iter().map(String::as_str))
            .collect();
        assert!(tools.contains(&"get_node"));
        assert!(!tools.contains(&"update_schema"));
        assert!(!tools.contains(&"update_node"));
        assert!(!tools.contains(&"create_relationship"));
    }

    /// A picked option is led by the pinned skill, whatever retrieval made of
    /// its words; the other candidates keep their order and scores.
    #[test]
    fn a_picked_option_is_led_by_the_pinned_skill() {
        let mut authoring = candidate("authoring", 0.87, &["get_play", "update_play"]);
        authoring.pinned = true;
        let led = led_by_pinned_skills(vec![
            candidate("editing", 0.94, &["update_node"]),
            authoring,
            candidate("research", 0.8, &["search_nodes"]),
        ]);

        assert_eq!(names(&led), ["authoring", "editing", "research"]);
        assert!(
            led[0].score > 0.94 && led[0].score < 0.941,
            "{}",
            led[0].score
        );
        assert_eq!(
            leading_tool_bearing_candidate(&led).map(|c| c.name.as_str()),
            Some("authoring")
        );

        // Of two pinned skills, the first one pinned leads.
        let mut second = candidate("second", 0.5, &["get_play"]);
        second.pinned = true;
        let mut first = candidate("first", 0.1, &["get_play"]);
        first.pinned = true;
        let both = led_by_pinned_skills(vec![
            first,
            second,
            candidate("editing", 0.94, &["update_node"]),
        ]);
        assert_eq!(
            leading_tool_bearing_candidate(&both).map(|c| c.name.as_str()),
            Some("first")
        );

        // A pinned skill that can remove user data does not lead on a pin.
        let mut deleting = candidate("deleting", 0.2, &["delete_node"]);
        deleting.pinned = true;
        let kept =
            led_by_pinned_skills(vec![candidate("editing", 0.94, &["update_node"]), deleting]);
        assert_eq!(names(&kept), ["editing", "deleting"]);
        assert_eq!(kept[1].score, 0.2);
    }

    /// On a lookup a pinned skill is kept with the tools that read. A skill
    /// that writes and is not pinned is left out, as before.
    #[test]
    fn a_lookup_keeps_a_pinned_skill_without_its_write_tools() {
        let mut authoring = candidate("authoring", 0.0, &["get_play", "update_play"]);
        authoring.pinned = true;
        let editing = candidate("editing", 0.8, &["update_node"]);
        let research = candidate("research", 0.9, &["search_nodes"]);

        let kept = read_only_candidates(vec![research.clone(), editing.clone(), authoring], false);
        assert_eq!(
            kept.iter()
                .map(|c| (c.name.as_str(), c.tools.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("research", vec!["search_nodes".to_string()]),
                ("authoring", vec!["get_play".to_string()]),
            ]
        );

        // With no pin the same lookup is narrowed as it always was.
        let unpinned = candidate("authoring", 0.0, &["get_play", "update_play"]);
        let kept = read_only_candidates(vec![research, editing, unpinned], false);
        assert_eq!(
            kept.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["research"]
        );
    }

    /// A pinned skill counts toward the offered set like any linked
    /// candidate: alone it holds the turn to its types, and beside an
    /// unlinked tool-bearing skill the turn stays open.
    #[test]
    fn a_pinned_skill_counts_toward_the_offered_set() {
        let authoring = pinned(linked("authoring", 0.0, &["update_play"], &["play"]));
        assert_eq!(
            offered_types(std::slice::from_ref(&authoring)),
            Some(vec!["play".to_string()])
        );

        let with_linked = [
            linked("Triage", 0.9, &["update_node"], &["issue"]),
            authoring.clone(),
        ];
        assert_eq!(
            offered_types(&with_linked),
            Some(vec!["issue".to_string(), "play".to_string()])
        );

        let with_unlinked = [candidate("research", 0.9, &["search_nodes"]), authoring];
        assert_eq!(offered_types(&with_unlinked), None);
    }

    /// A pin does not stand in for the destructive bar: a skill that can
    /// remove user data is offered only when retrieval scored the request as
    /// one for it, pinned or not.
    #[test]
    fn a_pin_does_not_clear_the_destructive_bar() {
        let deletion = pinned(candidate("deletion", 0.0, &["delete_node"]));
        assert!(skill_is_destructive(&deletion));
        assert!(!clears_score_gate(&deletion));
        assert!(stage2_permitted_names(std::slice::from_ref(&deletion)).is_empty());

        let scored = SkillCandidate {
            score: DESTRUCTIVE_SKILL_SCORE_BAR,
            ..deletion
        };
        assert!(clears_score_gate(&scored));
    }

    /// Linked metadata that names no type would make an `enum` nothing
    /// satisfies, so it yields no set rather than an empty one.
    #[test]
    fn linked_metadata_naming_no_type_yields_no_set() {
        assert_eq!(
            offered_types(&[linked("Triage", 0.9, &["update_node"], &[])]),
            None
        );
    }

    #[test]
    fn hold_to_offered_types_puts_the_set_on_tools_that_name_an_existing_type() {
        let offered = vec!["issue".to_string(), "bug".to_string()];
        let held =
            hold_to_offered_types(Tool::ALL.iter().map(|t| t.definition()).collect(), &offered);

        for (tool, def) in Tool::ALL.iter().zip(&held) {
            let unheld = tool.definition();
            match tool.existing_type_parameter() {
                Some(parameter) => assert_eq!(
                    def.parameters_schema["properties"][parameter]["enum"],
                    json!(offered),
                    "{} should hold {parameter} to the offered types",
                    def.name
                ),
                None => assert_eq!(
                    def.parameters_schema, unheld.parameters_schema,
                    "{} names no existing type and must be unchanged",
                    def.name
                ),
            }
            assert_eq!(def.description, unheld.description);
        }
    }
}
