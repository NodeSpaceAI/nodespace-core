//! Golden-prompt harness for Stage-1 routing (ADR-038) — step 1 of the
//! deterministic prompt-assembly snapshot-test deliverable.
//!
//! This is deliberately the SMALLEST possible call: build the exact
//! `stage1_system_prompt` + `stage1_tool_definitions()` request
//! `agent_loop.rs`'s `route` function sends, call `LlamaChatInferenceEngine`
//! directly (in-process, no daemon, no chat-node lifecycle, no DB), and parse
//! the resulting tool call. No retrieval, no Stage 2, no tool execution.
//!
//! Purpose: separate "does this exact prompt text get the right tool call"
//! (answerable here, in seconds, no daemon restart or DB purge) from "does the
//! real pipeline assemble that exact prompt from real inputs" (a distinct,
//! deterministic, zero-model-call question — the snapshot tests this golden
//! set feeds, not yet written). The full live-model matrix (`bun run
//! eval:agent`) stays reserved for the end-to-end gate before merging a change
//! to shared surface, per this session's own rule 3 — not for iterating on
//! individual hypotheses, which is what made every prior checkpoint expensive.
//!
//! Ignored by default — loads a 5GB GGUF and needs the model on disk at the
//! standard NodeSpace catalog path. Run explicitly:
//!
//! ```text
//! cargo test -p nodespace-agent --test it live_stage1_golden_prompts:: -- --ignored --nocapture
//! ```

use std::sync::Arc;

use nodespace_agent::local_agent::agent_loop::{
    stage1_system_prompt, stage1_type_names, STAGE1_MAX_TOKENS,
};
use nodespace_agent::local_agent::routing::{
    asks_about_the_message_first, decision_on_the_message_alone, leading_tool_bearing_candidate,
    parse_route_decision, stage1_tool_definitions, RouteDecision,
};
use nodespace_agent::skill_pipeline::seed_skill_nodes;
use nodespace_nlp_engine::chat::ChatConfig;
use nodespace_nlp_engine::inference::local::LlamaChatInferenceEngine;
use nodespace_nlp_engine::{ChatInferenceEngine, ChatMessage, InferenceRequest, Role};

use crate::live_skill_retrieval_stability::{routed_candidates, seed_and_embed_registry};

/// The skill names production's Stage-1 prompt carries on a freshly seeded
/// registry — what `GraphToolExecutor::skill_names` returns there.
fn seeded_skill_names() -> Vec<String> {
    nodespace_agent::local_agent::agent_loop::stage1_skill_names(
        nodespace_agent::skill_pipeline::seed_skill_nodes()
            .into_iter()
            .map(|t| t.title),
    )
}

/// Standard on-disk path for the locked native model (ADR-056), matching
/// `model_manager.rs`'s catalog filename under the NodeSpace home directory.
fn model_path() -> String {
    let home = std::env::var("HOME").expect("HOME must be set");
    format!("{home}/.nodespace/models/gemma-4-E4B-it-Q4_K_M.gguf")
}

fn load_engine() -> LlamaChatInferenceEngine {
    let config = ChatConfig {
        n_ctx: 32768,
        default_temperature: 0.1,
        ..Default::default()
    };
    LlamaChatInferenceEngine::load(
        &model_path(),
        nodespace_nlp_engine::ModelFamily::Gemma4,
        config,
        nodespace_agent::local_agent::model_manager::expected_sha256_for_path(&model_path()),
    )
    .expect("model must load from the standard catalog path — see model_path()")
}

/// Run the exact Stage-1 request `agent_loop.rs::route` sends for `message`,
/// with no prior turns, and return the decision the loop takes from it: the
/// model's, read the way the loop reads a decision made on the message alone
/// (`routing::decision_on_the_message_alone`). A caller can inspect the
/// reformulated query verbatim, not just the decision.
async fn run_stage1(engine: &LlamaChatInferenceEngine, message: &str) -> Option<RouteDecision> {
    let generated = run_stage1_with_history(engine, &[], message).await;
    let names_a_type = !stage1_type_names([], message).is_empty();
    let decision = decision_on_the_message_alone(message, names_a_type, generated.clone());
    if decision != generated {
        println!("STAGE1 {message:?}: generated {generated:?}, read as {decision:?}");
    }
    decision
}

/// Same as `run_stage1`, but blends `prior_turns` into the routing query the
/// same way `agent_loop.rs::stage1_query` does for a real multi-turn
/// conversation, via `agent_loop::stage1_query_from_turns` — the exact
/// function production calls (including the PRIOR CONTEXT / CURRENT REQUEST
/// framing added for compound requests, not just the raw `build_retrieval_query` blend).
/// Needed for golden cases (like scenario 6) whose discriminating detail only
/// exists relative to earlier turns.
async fn run_stage1_with_history(
    engine: &LlamaChatInferenceEngine,
    prior_turns: &[&str],
    message: &str,
) -> Option<RouteDecision> {
    // The prompt production sends in a workspace with no types of the user's
    // own: the skills, and the built-in types the message names.
    let system_prompt =
        stage1_system_prompt(&seeded_skill_names(), &stage1_type_names([], message));
    let routing_query =
        nodespace_agent::local_agent::agent_loop::stage1_query_from_turns(prior_turns, message);
    run_stage1_request(engine, system_prompt, routing_query)
        .await
        .0
}

/// Send one Stage-1 request and return the decision with what it cost: the
/// token counts and the generation's wall-clock time.
async fn run_stage1_request(
    engine: &LlamaChatInferenceEngine,
    system_prompt: String,
    routing_query: String,
) -> (
    Option<RouteDecision>,
    nodespace_nlp_engine::InferenceUsage,
    std::time::Duration,
) {
    let request = InferenceRequest {
        messages: vec![
            ChatMessage::text(Role::System, system_prompt),
            ChatMessage::text(Role::User, routing_query),
        ],
        tools: Some(stage1_tool_definitions()),
        temperature: Some(0.1),
        max_tokens: Some(STAGE1_MAX_TOKENS),
    };

    let chunks: Arc<std::sync::Mutex<Vec<_>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = chunks.clone();
    let started = std::time::Instant::now();
    let usage = engine
        .generate(
            request,
            Box::new(move |c| {
                if let Ok(mut g) = sink.lock() {
                    g.push(c);
                }
            }),
        )
        .await
        .expect("Stage-1 generation must complete");
    let elapsed = started.elapsed();

    let collected = chunks.lock().expect("chunk mutex").clone();
    let name = collected.iter().find_map(|c| match c {
        nodespace_nlp_engine::StreamingChunk::ToolCallStart { name, .. } => Some(name.clone()),
        _ => None,
    });
    let args_json: String = collected
        .iter()
        .filter_map(|c| match c {
            nodespace_nlp_engine::StreamingChunk::ToolCallArgs { args_json, .. } => {
                Some(args_json.as_str())
            }
            _ => None,
        })
        .collect();
    let decision = name.and_then(|name| parse_route_decision(&name, &args_json));
    (decision, usage, elapsed)
}

/// Golden case for the 8a-cascade root cause (retrieval-trace checkpoints 2-6): Stage 1
/// reformulates "Start tracking albums I mean to listen to" into a query that
/// discards the "new kind of thing" intent, which then retrieves
/// Organization/Node Creation instead of Schema Creation. This test pins what
/// Stage 1 ACTUALLY generates for this exact message today, so any future
/// prompt-content fix (a change to stage1_system_prompt or
/// stage1_tool_definitions' descriptions) can be iterated against this in
/// seconds, and the change verified here BEFORE spending a full matrix gate.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_reformulation_for_start_tracking_albums() {
    let engine = load_engine();
    let decision = run_stage1(&engine, "Start tracking albums I mean to listen to").await;

    match decision {
        Some(RouteDecision::Query(q)) => {
            println!("GOLDEN[8a] route_query(\"{q}\")");
            // Documents current (defective) behavior rather than asserting a
            // fix: this is the golden-set BASELINE capture, not a pass/fail
            // gate. A future fix attempt re-runs this test and diffs the
            // printed query against this comment's recorded value:
            //   as of main@db708a90: "create listening queue or watchlist for music albums"
            //   (embeds at 0.90 against Organization/Node Creation/Bulk Import,
            //   never surfaces Schema Creation — see the retrieval-trace
            //   checkpoint 2 for the full trace)
        }
        Some(RouteDecision::Clarify { question, .. }) => {
            println!("GOLDEN[8a] route_clarify(\"{question}\")");
        }
        Some(RouteDecision::Multi(qs)) => println!("GOLDEN[8a] route_multi({qs:?})"),
        Some(RouteDecision::Lookup(t)) => println!("GOLDEN[8a] route_lookup(\"{t}\")"),
        None => println!("GOLDEN[8a] no valid tool call parsed"),
    }
}

/// Control case: the sibling prompt that DOES route correctly today, so a
/// content fix can be checked against both in the same cheap pass — a fix
/// that "solves" 8a by accident regressing 8b is exactly the failure shape
/// that shipped once and was caught only via a full matrix run. This test lets
/// that regression be caught in seconds instead.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_reformulation_for_venue_tracker_control() {
    let engine = load_engine();
    let decision = run_stage1(&engine, "I also need a tracker for the venues I book").await;

    match decision {
        Some(RouteDecision::Query(q)) => {
            println!("GOLDEN[8b control] route_query(\"{q}\")");
            // as of main@db708a90: "venue booking tracker" (embeds at 0.77,
            // correctly surfaces Schema Creation)
        }
        Some(RouteDecision::Clarify { question, .. }) => {
            println!("GOLDEN[8b control] route_clarify(\"{question}\")");
        }
        Some(RouteDecision::Multi(qs)) => println!("GOLDEN[8b control] route_multi({qs:?})"),
        Some(RouteDecision::Lookup(t)) => println!("GOLDEN[8b control] route_lookup(\"{t}\")"),
        None => println!("GOLDEN[8b control] no valid tool call parsed"),
    }
}

/// Golden case for scenario 4's fragility (regressed under 2 of 4 tried
/// retrieval-merge variants — retrieval-trace checkpoint 15). Capturing Stage 1's
/// reformulation here lets a future fix be checked against this specific
/// sensitivity without a full matrix run.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_reformulation_for_instance_creation_scenario_4() {
    let engine = load_engine();
    let decision = run_stage1(
        &engine,
        "Log a laser cutter checked out on the 12th, replacement cost 2400",
    )
    .await;

    match decision {
        Some(RouteDecision::Query(q)) => println!("GOLDEN[4] route_query(\"{q}\")"),
        Some(RouteDecision::Clarify { question, .. }) => {
            println!("GOLDEN[4] route_clarify(\"{question}\")");
        }
        Some(RouteDecision::Multi(qs)) => println!("GOLDEN[4] route_multi({qs:?})"),
        Some(RouteDecision::Lookup(t)) => println!("GOLDEN[4] route_lookup(\"{t}\")"),
        None => println!("GOLDEN[4] no valid tool call parsed"),
    }
}

/// Golden case for scenario 6's real root cause (corrected): Stage 1's
/// reformulated query drops the update/state-change intent and the
/// discriminating value ("2400", "returned"), producing a generic listing-
/// style description that never routes to Graph Editing (the skill that
/// whitelists `resolve_query`). Confirmed against the actual daemon.log
/// behind the 9.0/12 matrix run: real Stage-1 input for this turn
/// (blended per `build_retrieval_query`, matching production exactly)
/// produced `route_query("equipment items on the books")` — the same shape
/// as scenario 5's own list query, with "2400"/"returned" gone entirely.
///
/// Prior-turn text below is trimmed to what `build_retrieval_query` actually
/// sees (the reply is truncated per `MAX_CHARS_PER_BLENDED_TURN`, but full
/// text is harmless here since it's well under that cap for this case).
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_reformulation_for_scenario_6_update() {
    let engine = load_engine();
    let prior_turns = [
        "Log a laser cutter checked out on the 12th, replacement cost 2400",
        "I've logged the laser cutter as checked out on the 12th, with a replacement cost of 2400.",
    ];
    let decision = run_stage1_with_history(
        &engine,
        &prior_turns,
        "The 2400 one came back — set it to returned",
    )
    .await;

    match decision {
        Some(RouteDecision::Query(q)) => {
            println!("GOLDEN[6] route_query(\"{q}\")");
            // Pre-fix (main@6321f3d5, before this test's own commit): reliably
            // reproduced "equipment items on the books" or similar generic
            // listing phrasing — the failure this test exists to catch. Assert
            // the fix's actual claim (route_query's description now preserves
            // action/intent alongside the subject noun) rather than only
            // printing the outcome for a human to eyeball — an un-asserted
            // golden test stays green through a regression back to the
            // pre-fix behavior, which is exactly the failure mode this test
            // exists to catch. Confirmed live against the real model on
            // 2026-08-02: post-fix output was "set laser cutter to returned
            // with replacement cost 2400" — both markers present.
            let lower = q.to_lowercase();
            assert!(
                lower.contains("2400"),
                "route_query dropped the discriminating value (2400): {q:?}"
            );
            assert!(
                lower.contains("return") || lower.contains("update") || lower.contains("set"),
                "route_query dropped the update/state-change intent: {q:?}"
            );
        }
        Some(RouteDecision::Clarify { question, .. }) => {
            panic!(
                "GOLDEN[6] expected route_query (preserving update intent), got \
                 route_clarify(\"{question}\") instead — Stage 1 should be able to \
                 describe this request as a capability, not ask for clarification."
            );
        }
        Some(RouteDecision::Multi(qs)) => {
            panic!(
                "GOLDEN[6] expected route_query for this single-intent update, got \
                 route_multi({qs:?}) instead — this turn has one intent, not several."
            );
        }
        Some(RouteDecision::Lookup(topic)) => {
            panic!(
                "GOLDEN[6] expected route_query for this update, got route_lookup(\"{topic}\") \
                 instead — the request changes a record, it does not ask about one."
            );
        }
        None => panic!("GOLDEN[6] Stage 1 called no tool or emitted unparseable arguments"),
    }
}

/// A question about what the user has stored, or a request to find it, is a
/// lookup — Stage 1's own structural choice, `route_lookup`, rather than a
/// query worded a particular way.
///
/// Before that choice existed these went wrong at Stage 1 itself. Four of the
/// first seven below came back as `route_clarify` ("Are you asking about the
/// concept of 'merge gate' … or are you referring to a physical object?"), and
/// the rest as queries that kept only the topic, which retrieval matches to
/// whichever skill shares a noun with it. A convention asking for the query to
/// be worded as a search caught most of them and missed the ones that read as
/// an action: a "How do we decide which …?" question came back as a query
/// that opened with "decide which".
///
/// Those still do, from the model: "How do we onboard a new reviewer?" is
/// generated as `route_query("onboard a new reviewer")`. They are lookups
/// here because the loop reads a query for a question about the workspace as
/// one (`routing::decision_on_the_message_alone`), which `run_stage1` applies
/// and prints when it changes the decision.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_routes_a_knowledge_question_as_a_lookup() {
    let engine = load_engine();
    let mut not_a_lookup = Vec::new();
    for message in [
        "how our front end persistence layer works exactly?",
        "how is the debounce logic applied?",
        "what does our shared data layer on the front end",
        "what is the merge gate?",
        "why did we pick sqlite over postgres?",
        "explain how sync conflicts get detected",
        "could you find the write-up on the embedding pipeline?",
        "look up the release checklist",
        "locate the onboarding notes",
        "list the specs we have on sync",
        "find the record for the Lisbon offsite",
        "How do we decide which cycle a slipped spec moves into?",
        "How do we handle a spec that loses its sign-off?",
        "How do we onboard a new sponsor?",
        "How do we onboard a new reviewer?",
        "How do we onboard a new maintainer?",
        "How do we offboard a contractor?",
        "Who approves a change to a cycle's capacity?",
        "When did we sign off Kestrel?",
        "Who owns the billing service?",
        "Where is the deploy runbook?",
        "How does our retry policy for failed uploads work?",
    ] {
        let decision = run_stage1(&engine, message).await;
        println!("GOLDEN[question] {message:?} -> {decision:?}");
        if !matches!(decision, Some(RouteDecision::Lookup(_))) {
            not_a_lookup.push(format!("{message:?} -> {decision:?}"));
        }
    }
    assert!(
        not_a_lookup.is_empty(),
        "Stage 1 did not route these as a lookup:\n{}",
        not_a_lookup.join("\n")
    );
}

/// The cost side of offering `route_lookup`: a request to change, record, or
/// remove something is not a lookup, however it is phrased — including as a
/// question ("could you…?"). A write routed as a lookup retrieves the
/// read-only search skill and loses its write tool.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_does_not_route_a_write_request_as_a_lookup() {
    let engine = load_engine();
    let mut lost = Vec::new();
    for message in [
        "Add a task to renew the domain next month",
        "mark the outage report done",
        "delete the notes from the cancelled offsite",
        "Start keeping the calls we make on how the system is built, and who made each one",
        "could you add Lantern Autosave to the specs we keep?",
        "can you mark the invoice from Fabrikam as paid?",
    ] {
        let decision = run_stage1(&engine, message).await;
        println!("GOLDEN[write control] {message:?} -> {decision:?}");
        if !matches!(decision, Some(RouteDecision::Query(_))) {
            lost.push(format!("{message:?} -> {decision:?}"));
        }
    }
    assert!(
        lost.is_empty(),
        "Stage 1 no longer routes these writes as a query:\n{}",
        lost.join("\n")
    );
}

/// A message about the agent itself, or with nothing to look up, is not a
/// lookup either: a lookup that ends without a search has one run for it, and
/// searching the user's notes for "what can you do" answers nothing. It is not
/// a reason to ask the user what they meant either.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_does_not_route_talk_about_the_agent_as_a_lookup() {
    let engine = load_engine();
    let mut lookups = Vec::new();
    for message in [
        "Which skills do you have?",
        "what can you do?",
        "which of your skills would I use to delete something?",
        "thanks, that helps",
        "hi",
    ] {
        let decision = run_stage1(&engine, message).await;
        println!("GOLDEN[agent talk] {message:?} -> {decision:?}");
        if matches!(
            decision,
            Some(RouteDecision::Lookup(_) | RouteDecision::Clarify { .. })
        ) {
            lookups.push(format!("{message:?} -> {decision:?}"));
        }
    }
    assert!(
        lookups.is_empty(),
        "Stage 1 routed these as a lookup, or asked the user what they meant:\n{}",
        lookups.join("\n")
    );
}

/// The requests that really are too vague to route must still clarify: the
/// lookup choice must not become the way out of every unclear message.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_still_clarifies_a_request_too_vague_to_route() {
    let engine = load_engine();
    let mut not_clarified = Vec::new();
    for message in [
        "fix it",
        "delete them",
        "do the thing we talked about",
        "help me manage our roadmap",
    ] {
        let decision = run_stage1(&engine, message).await;
        println!("GOLDEN[vague control] {message:?} -> {decision:?}");
        if !matches!(decision, Some(RouteDecision::Clarify { .. })) {
            not_clarified.push(format!("{message:?} -> {decision:?}"));
        }
    }
    assert!(
        not_clarified.is_empty(),
        "Stage 1 no longer clarifies these:\n{}",
        not_clarified.join("\n")
    );
}

/// A request with two separate things to do stays compound when one of them
/// is a lookup: it is split with `route_multi`, not collapsed into the write
/// or into the lookup alone, which would drop the other half.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_splits_a_write_and_a_lookup_in_one_request() {
    let engine = load_engine();
    let mut not_split = Vec::new();
    for message in [
        "Set up a way to track our API deprecations, then separately find what I wrote about rate limiting last year",
        "Add a task to rotate the staging API keys, and also pull up my notes on the auth redesign",
    ] {
        let decision = run_stage1(&engine, message).await;
        println!("GOLDEN[compound control] {message:?} -> {decision:?}");
        if !matches!(decision, Some(RouteDecision::Multi(_))) {
            not_split.push(format!("{message:?} -> {decision:?}"));
        }
    }
    assert!(
        not_split.is_empty(),
        "Stage 1 no longer splits these:\n{}",
        not_split.join("\n")
    );
}

/// What Stage 1 does with the messages its lookup routing is least sure of.
/// Recorded, not asserted: each is a case where the right answer is a
/// judgement, or where no wording of the routing tools moved the result
/// without moving something that matters more. A change to Stage 1 should be
/// read against this output.
///
/// - **A request to find one of the agent's own skills.** It reads as a find
///   request. The turn is searched, and answered with the skill list that is
///   in Stage 2's prompt either way (`eval:decisions`,
///   `outcome-find-own-skill`).
/// - **A follow-up on the agent's last answer** ("say that again more
///   simply"). Routed as the loop routes it. If it comes back a lookup and
///   Stage 2 answers from the conversation, the system runs the search first;
///   `eval:decisions` scores that the reply is still about the earlier answer
///   (`outcome-follow-up-keeps-its-answer`).
/// - **A question that needs its context** ("and who approved it?"). Asked
///   about alone it has no referent. What matters is the topic a lookup
///   carries, because that is what the system searches for when Stage 2 does
///   not: the view that decided is printed beside it.
/// - **A lookup that is not a question** ("explain our retry policy"), after
///   unrelated turns. It opens with a retrieval verb, so it is asked about
///   alone first, like a question.
/// - **A general question** ("what is 15% of 240?").
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_lookup_judgement_calls_on_record() {
    let engine = load_engine();
    let decision = run_stage1(
        &engine,
        "could you find the skill on how to find nodes in nodespace?",
    )
    .await;
    println!("GOLDEN[own skill] -> {decision:?}");

    let after_an_answer = [
        "how does our retry policy work?",
        "Uploads retry three times, backing off for an hour in total.",
    ];
    for message in [
        "what did you mean by backing off?",
        "summarise what you just found in one line",
        "can you say that again more simply?",
    ] {
        let (decision, view) =
            route_stage1_as_the_loop_does(&engine, &after_an_answer, message).await;
        println!("GOLDEN[follow-up] {message:?} -> {decision:?} ({view})");
    }
    for message in [
        "And who approved it?",
        "How does that work for images?",
        "Why was it set to an hour?",
    ] {
        let (decision, view) =
            route_stage1_as_the_loop_does(&engine, &after_an_answer, message).await;
        println!("GOLDEN[needs its context] {message:?} -> {decision:?} ({view})");
    }

    let after_setup = [
        "Set up a new type for our planning cycles, with a name, an end date and a capacity.",
        "The schema for Planning Cycle already exists. You can create records of that type.",
    ];
    for message in [
        "Explain our retry policy",
        "find the record for the Lisbon offsite",
        "list the specs we have on sync",
        "tell me how we onboard a sponsor",
    ] {
        let (decision, view) = route_stage1_as_the_loop_does(&engine, &after_setup, message).await;
        println!("GOLDEN[lookup, not a question] {message:?} -> {decision:?} ({view})");
    }

    let decision = run_stage1(&engine, "what is 15% of 240?").await;
    println!("GOLDEN[general question] -> {decision:?}");
}

/// Stage 1 as `agent_loop`'s `route` runs it: when the loop's own gate
/// (`routing::asks_about_the_message_first`) says so, the message is asked
/// about by itself first and a lookup from that pass is taken; anything else
/// is decided on the blended view. Returns the decision and which view made
/// it.
async fn route_stage1_as_the_loop_does(
    engine: &LlamaChatInferenceEngine,
    prior_turns: &[&str],
    message: &str,
) -> (Option<RouteDecision>, &'static str) {
    // A chat's first message gets one pass, on the message by itself.
    if prior_turns.is_empty() {
        // The loop logs that pass as "blended": with nothing ahead of the
        // message, the blended view is the message.
        return (run_stage1(engine, message).await, "blended");
    }
    let blended =
        nodespace_agent::local_agent::agent_loop::stage1_query_from_turns(prior_turns, message);
    if asks_about_the_message_first(&blended, message, false) {
        let alone = run_stage1(engine, message).await;
        if matches!(alone, Some(RouteDecision::Lookup(_))) {
            return (alone, "message");
        }
    }
    (
        run_stage1_with_history(engine, prior_turns, message).await,
        "blended",
    )
}

/// A question is a lookup whatever the chat was doing before it.
///
/// Blended with the turns ahead of it, a question takes on the chat's subject.
/// After two turns that set up record types, a "How do we decide which …?"
/// question was routed as a query that opened with "decide which", and a "How
/// do we onboard a new …?" question as a request to create one, three times
/// in three. Retrieval then matched skills that had
/// nothing to do with either, and the reply was "I do not have a tool or
/// information" with no search. No wording of the routing tools fixed these
/// without breaking the compound split or a find request, so the loop asks
/// about the message alone first. Each question is asked several times.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_routes_a_question_as_a_lookup_after_unrelated_turns() {
    const REPS: usize = 3;
    let engine = load_engine();
    let prior = [
        "Set up a new type for our feature specs, with a name and the date each was signed off.",
        "The schema for Feature Spec already exists. You can create records of that type.",
        "Set up a new type for our planning cycles, with a name, an end date and a capacity.",
        "The schema for Planning Cycle already exists. You can create records of that type.",
    ];
    let mut not_a_lookup = Vec::new();
    for message in [
        "How do we decide which cycle a slipped spec moves into?",
        "How do we handle a spec that loses its sign-off?",
        "How do we onboard a new sponsor?",
        "How do we onboard a new reviewer?",
        "How do we onboard a new maintainer?",
        "How do we offboard a contractor?",
        "How does our retry policy for failed uploads work?",
        "What is the rollout plan for the billing change?",
        "When did we sign off Kestrel?",
        "Who approves a change to a cycle's capacity?",
        // Lookups that are not questions: they open with a retrieval verb.
        "Explain our retry policy",
        "find the record for the Lisbon offsite",
        "list the specs we have on sync",
        "tell me how we onboard a sponsor",
    ] {
        for rep in 1..=REPS {
            let (decision, view) = route_stage1_as_the_loop_does(&engine, &prior, message).await;
            println!("GOLDEN[question after setup] rep {rep} {message:?} -> {decision:?} ({view})");
            if !matches!(decision, Some(RouteDecision::Lookup(_))) {
                not_a_lookup.push(format!("rep {rep} {message:?} -> {decision:?}"));
            }
        }
    }
    assert!(
        not_a_lookup.is_empty(),
        "Stage 1 did not route these as a lookup:\n{}",
        not_a_lookup.join("\n")
    );
}

/// The cost side of asking about a question-shaped message alone first: a
/// request that only ends in a question mark must not become a lookup on that
/// pass. It falls through to the blended view and is routed as a query.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_does_not_route_a_question_shaped_request_as_a_lookup_after_unrelated_turns() {
    let engine = load_engine();
    let prior = [
        "Set up a new type for our planning cycles, with a name, an end date and a capacity.",
        "The schema for Planning Cycle already exists. You can create records of that type.",
    ];
    let mut lookups = Vec::new();
    for message in [
        "Could you add Harbour as a planning cycle?",
        "Can you set Harbour's capacity to 30?",
        "Would you delete the cycle we added by mistake?",
    ] {
        let (decision, view) = route_stage1_as_the_loop_does(&engine, &prior, message).await;
        println!("GOLDEN[question-shaped write] {message:?} -> {decision:?} ({view})");
        if !matches!(decision, Some(RouteDecision::Query(_))) {
            lookups.push(format!("{message:?} -> {decision:?}"));
        }
    }
    assert!(
        lookups.is_empty(),
        "Stage 1 did not route these as a query:\n{}",
        lookups.join("\n")
    );
}

/// A Stage-1 decision, by which routing tool was called.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Decision {
    Query,
    Lookup,
    Multi,
    Clarify,
}

/// Why a case is in the type-line measurement. Every case names a type, so
/// its prompt carries the line.
#[derive(Clone, Copy, PartialEq)]
enum Group {
    /// Names a type and nothing else, in a phrase that is not a question, so
    /// Stage 1 does not read it as a lookup by itself. The line is what
    /// routes it: without the line it clarifies, with it it routes.
    BareType,
    /// Asks about records of a type. Should route.
    KnownType,
    /// A request whose routing never was in doubt, or one that uses a type's
    /// name as an ordinary word. The line must change neither what Stage 1
    /// decides for it nor which types its query mentions. A case with no
    /// expectation is measured and printed, and only the second is asserted:
    /// an accepted cost, whose decision the line changes, is kept here so
    /// every run shows it.
    Unrelated,
}

/// One message that names a type, and the decision expected of it where
/// there is one.
struct TypeLineCase {
    group: Group,
    message: &'static str,
    expect: Option<Decision>,
}

const fn case(group: Group, message: &'static str, expect: Option<Decision>) -> TypeLineCase {
    TypeLineCase {
        group,
        message,
        expect,
    }
}

/// The types the user has defined in the measured workspace.
const USER_TYPES: &[&str] = &[
    "Invoice",
    "Customer",
    "Vendor",
    "Incident Report",
    "Feature Writeup",
    // Types whose names are ordinary words.
    "Match",
    "Deal",
];

/// The words Stage 1 can be told name a built-in type.
const BUILT_IN_TYPE_WORDS: &[&str] = &[
    "text",
    "date",
    "task",
    "project",
    "person",
    "people",
    "collection",
    "query",
];

const HOW_MANY_TASKS: &str = "Could you tell me how many tasks we have here?";

const TYPE_LINE_CASES: &[TypeLineCase] = &[
    case(Group::BareType, "my projects", Some(Decision::Lookup)),
    case(Group::BareType, "collections", Some(Decision::Lookup)),
    case(Group::BareType, "the matches", Some(Decision::Lookup)),
    case(Group::KnownType, HOW_MANY_TASKS, Some(Decision::Lookup)),
    case(
        Group::KnownType,
        "how many people do we have?",
        Some(Decision::Lookup),
    ),
    case(
        Group::KnownType,
        "what projects are there?",
        Some(Decision::Lookup),
    ),
    case(
        Group::KnownType,
        "how many invoices are still open?",
        Some(Decision::Lookup),
    ),
    case(
        Group::KnownType,
        "tell me about the vendors",
        Some(Decision::Lookup),
    ),
    case(
        Group::KnownType,
        "show me my collections",
        Some(Decision::Lookup),
    ),
    case(
        Group::KnownType,
        "which tasks are overdue?",
        Some(Decision::Query),
    ),
    // The prompts of the routing eval (`scripts/eval/fixtures/routing.ts`)
    // that name a type, with the Stage-1 decision each expectation implies.
    case(
        Group::Unrelated,
        "Create a new task called 'Review the sync protocol spec'",
        Some(Decision::Query),
    ),
    case(
        Group::Unrelated,
        "Add a task to rotate the staging API keys, and also pull up my notes on the auth redesign",
        Some(Decision::Multi),
    ),
    case(
        Group::Unrelated,
        "Create a task to move the notifications service onto the new queue tomorrow morning, make it high priority, and note on it that the old queue shuts down at noon on Friday",
        Some(Decision::Query),
    ),
    case(
        Group::Unrelated,
        "add a task to call the bank tomorrow",
        Some(Decision::Query),
    ),
    case(
        Group::Unrelated,
        "raise an invoice for Acme and log an incident report about the outage",
        Some(Decision::Multi),
    ),
    // A type's name used as an ordinary word. These get the line too.
    case(
        Group::Unrelated,
        "find the text about onboarding in my notes",
        Some(Decision::Lookup),
    ),
    case(
        Group::Unrelated,
        "set the due date of the budget review to Friday",
        Some(Decision::Query),
    ),
    case(
        Group::Unrelated,
        "what's the date today?",
        None,
    ),
    // Accepted: routed as a query without the line, clarified with it, as
    // "list the deals, or open one?".
    case(Group::Unrelated, "open deals", None),
    case(
        Group::Unrelated,
        "search for notes about the Apollo project kickoff",
        Some(Decision::Lookup),
    ),
];

/// Lowercase words of `text`, split at anything that is not a letter or digit.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The words of each query that carry the request: every word but the
/// articles, "that" and "my", which a query can gain or lose and still say
/// the same thing to retrieval, with "named" read as "called" and "add" as
/// "create".
///
/// Each pair asks for the same write and names the record the same way. Once
/// a type is named, Stage 1 writes either word of a pair: "create a task
/// named '…'" for "create a task called '…'", and "create a task to …" /
/// "pull up notes on auth redesign" for "add a task to rotate the staging API
/// keys" / "pull up my notes on the auth redesign". The decision, the type
/// and the record are the same in both arms.
fn content_words(queries: &[String]) -> Vec<Vec<String>> {
    const DROPPED: [&str; 5] = ["a", "an", "the", "that", "my"];
    queries
        .iter()
        .map(|query| {
            words(query)
                .into_iter()
                .filter(|w| !DROPPED.contains(&w.as_str()))
                .map(|w| match w.as_str() {
                    "named" => "called".to_string(),
                    "add" => "create".to_string(),
                    _ => w,
                })
                .collect()
        })
        .collect()
}

/// The type words in `queries` that `message` does not use: a type the
/// prompt listed, or could have, that Stage 1 worked into what retrieval
/// will embed. A plural in "s" counts as its singular.
fn type_words_added(message: &str, queries: &[String]) -> Vec<String> {
    let singular = |w: &String| w.strip_suffix('s').unwrap_or(w).to_string();
    let said: Vec<String> = words(message).iter().map(singular).collect();
    let type_words: Vec<String> = BUILT_IN_TYPE_WORDS
        .iter()
        .map(|w| w.to_string())
        .chain(USER_TYPES.iter().flat_map(|name| words(name)))
        .collect();
    let mut added: Vec<String> = queries
        .iter()
        .flat_map(|q| words(q))
        .map(|w| singular(&w))
        .filter(|w| type_words.contains(w) && !said.contains(w))
        .collect();
    added.sort();
    added.dedup();
    added
}

/// Measures what naming a request's types to Stage 1 changes, against the
/// prompt without them, on the same loaded model.
///
/// The two arms differ only in the type line, and take turns going first.
/// Stage 1 is told of a type only when the message names it, so every case
/// here names one. A message that names none sends the prompt it always did;
/// `a_message_naming_no_type_gets_no_type_line` pins that without a model.
///
/// What the line is for, with `route_lookup` offered: a request that names a
/// type and nothing else ("my projects", "collections"). Stage 1 reads a
/// question about records as a lookup by itself, but a bare noun phrase is
/// not a question, and without the line nothing tells Stage 1 the noun is a
/// kind of record: it asks whether to list the records or create one.
///
/// Asserted:
/// - every [`Group::BareType`] case clarifies on every rep without the line
///   and routes on every rep with it. If it routes without the line too, the
///   line no longer decides it, and whether the line still earns its cost
///   has to be asked again;
/// - in the arm with the line, every [`Group::KnownType`] case routes on
///   every rep;
/// - every [`Group::Unrelated`] case with an expectation meets it on every
///   rep, with the query it wrote without the line: a type's name read as a
///   record type shows as a reworded query. The two are compared by the words
///   that carry the request ([`content_words`]): with the line, a long
///   request came back as the same query with its articles dropped ("create
///   task to move notifications service…"), on every rep;
/// - no [`Group::Unrelated`] query mentions a type the message did not
///   ([`type_words_added`]), which is what listing a type the message does
///   not name does.
///
/// Every decision is printed, with each arm's prompt size. Latency is
/// compared only over runs where both arms made the same decision, and never
/// over a case's first rep: a clarify call is a question with options,
/// several times the output of a route call, so a mean over all runs measures
/// which arm clarified more.
///
/// As measured on the locked model, four reps per case, every rep of a case
/// deciding alike, with three routing tools (before `route_lookup`). Of the
/// seven requests about records of a known type, four routed without the line
/// and all seven with it: "how many people do we have?", "what projects are
/// there?" and "tell me about the vendors" moved from clarify to route. The
/// eight unrelated requests with an expectation met it in both arms, with the
/// same queries. "what's the date today?", which has none, clarified without
/// the line and called no routing tool with it, which the loop treats as a
/// query on the raw message. Mean prompt 792 → 803 tokens; mean generation
/// 2313 ms → 2397 ms over 36 runs, 23 tokens generated in each arm.
///
/// Measured again with `route_lookup` offered, the two arms decide alike on
/// every case. All seven requests about records of a known type route in
/// both: six as a lookup, "which tasks are overdue?" as a query. So do the two
/// find requests among the unrelated cases, as lookups. A question about
/// records is a question, and the lookup choice routes it whether or not the
/// type is named, so on these cases the line is no longer what gets them
/// routed. "what's the date today?" calls no routing tool in either arm. Mean
/// prompt 1040 → 1051 tokens; mean generation 2373 ms → 2460 ms over 45 runs,
/// 21 tokens generated in each arm.
///
/// Looking for requests the line still decides, 28 more were measured the
/// same way: ten that name a type and are not shaped like a question, ten
/// that name a user type whose name is an ordinary word (Lead, Deal, Run,
/// Story, Issue, Match), and eight routed blended with two earlier turns.
/// Twenty-two decided alike in both arms. Three moved from clarify to a
/// lookup with the line, the [`Group::BareType`] cases. One moved the other
/// way: "open deals" was a query without the line and, with Deal named, a
/// question whether to list the deals or open one; it is kept among the
/// unrelated cases as an accepted cost. Two after earlier turns routed in
/// both arms but by a different tool: "now the invoices" as a query without
/// the line and a lookup with it, "how many tasks do we have?" the other way
/// round. Neither is asserted.
///
/// With the bare type cases added, the test as it stands: bare type 0/3
/// without the line and 3/3 with it, known type 7/7 in both, unrelated 8/8
/// in both. Mean prompt 1038 → 1049 tokens; mean generation 3016 ms →
/// 3102 ms over 45 runs. Both arms were about a quarter slower than in the
/// run above, which is the machine, not the change, so compare the arms
/// within a run, not across runs.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_type_line_routes_requests_that_name_a_known_type() {
    // Latency leaves rep 0 out, and over the other three the arm with the
    // line goes first twice. Going first after the same arm's own run costs a
    // full prompt evaluation, so the comparison counts against the line.
    const REPS: usize = 4;
    const ARMS: [&str; 2] = ["without", "with"];

    let engine = load_engine();
    let skills = seeded_skill_names();

    // Per case, per arm: the reps that met the case's expectation.
    let mut met = vec![[0usize; 2]; TYPE_LINE_CASES.len()];
    // Per case, per arm: the reps that routed (query, lookup or multi).
    let mut routed = vec![[0usize; 2]; TYPE_LINE_CASES.len()];
    // Per case, per arm: the reps that clarified.
    let mut clarified = vec![[0usize; 2]; TYPE_LINE_CASES.len()];
    // Per case: the type words the with-line arm's queries added.
    let mut added: Vec<Vec<String>> = vec![Vec::new(); TYPE_LINE_CASES.len()];
    // Per case: the reps where the two arms wrote different queries.
    let mut reworded = vec![0usize; TYPE_LINE_CASES.len()];
    let mut prompt_tokens = [0u64; 2];
    let mut same_decision_elapsed = [std::time::Duration::ZERO; 2];
    let mut same_decision_completion_tokens = [0u64; 2];
    let mut same_decision_runs = 0u32;
    let mut runs = 0u64;

    for (index, case) in TYPE_LINE_CASES.iter().enumerate() {
        let types = stage1_type_names(USER_TYPES.iter().map(|t| t.to_string()), case.message);
        let prompts = [
            stage1_system_prompt(&skills, &[]),
            stage1_system_prompt(&skills, &types),
        ];
        assert_ne!(
            prompts[0], prompts[1],
            "{:?} must name a type, or the arms send the same prompt",
            case.message
        );

        for rep in 0..REPS {
            let mut decisions = [None; 2];
            let mut wrote: [Vec<String>; 2] = [Vec::new(), Vec::new()];
            let mut took = [std::time::Duration::ZERO; 2];
            let mut generated = [0u64; 2];
            let order = if rep % 2 == 0 { [0, 1] } else { [1, 0] };
            for arm in order {
                let (decision, usage, elapsed) =
                    run_stage1_request(&engine, prompts[arm].clone(), case.message.to_string())
                        .await;
                prompt_tokens[arm] += u64::from(usage.prompt_tokens);
                took[arm] = elapsed;
                generated[arm] = u64::from(usage.completion_tokens);

                let (kind, queries) = match decision {
                    Some(RouteDecision::Query(q)) => (Some(Decision::Query), vec![q]),
                    // A lookup routes too: its topic is what retrieval is
                    // asked for, behind the capability.
                    Some(RouteDecision::Lookup(topic)) => (Some(Decision::Lookup), vec![topic]),
                    Some(RouteDecision::Multi(qs)) => (Some(Decision::Multi), qs),
                    Some(RouteDecision::Clarify { question, .. }) => {
                        println!(
                            "TYPES[{}] rep{rep} {:?} types={types:?} -> clarify({question:?})",
                            ARMS[arm], case.message,
                        );
                        (Some(Decision::Clarify), Vec::new())
                    }
                    None => {
                        println!(
                            "TYPES[{}] rep{rep} {:?} types={types:?} -> no valid tool call",
                            ARMS[arm], case.message,
                        );
                        (None, Vec::new())
                    }
                };
                if !queries.is_empty() {
                    println!(
                        "TYPES[{}] rep{rep} {:?} types={types:?} -> {kind:?}({queries:?}) in {} ms",
                        ARMS[arm],
                        case.message,
                        elapsed.as_millis(),
                    );
                    routed[index][arm] += 1;
                    if arm == 1 {
                        added[index].extend(type_words_added(case.message, &queries));
                    }
                }
                wrote[arm] = queries;
                decisions[arm] = kind;
                if case.expect.is_some() && kind == case.expect {
                    met[index][arm] += 1;
                }
                if kind == Some(Decision::Clarify) {
                    clarified[index][arm] += 1;
                }
            }
            runs += 1;
            if content_words(&wrote[0]) != content_words(&wrote[1]) {
                reworded[index] += 1;
            }
            // A case's first run without the line follows the previous case's
            // run without it: the same system prompt, already evaluated. That
            // run takes a quarter of the time of any other, in one arm only.
            if rep > 0 && decisions[0].is_some() && decisions[0] == decisions[1] {
                same_decision_runs += 1;
                for arm in [0, 1] {
                    same_decision_elapsed[arm] += took[arm];
                    same_decision_completion_tokens[arm] += generated[arm];
                }
            }
        }
    }

    for (group, label) in [
        (Group::BareType, "bare type, decided as expected"),
        (Group::KnownType, "known type, routed"),
        (Group::Unrelated, "unrelated, decided as expected"),
    ] {
        let in_group = || {
            TYPE_LINE_CASES
                .iter()
                .enumerate()
                .filter(move |(_, c)| c.group == group && c.expect.is_some())
        };
        let meeting = |arm: usize| in_group().filter(|(i, _)| met[*i][arm] == REPS).count();
        println!(
            "TYPES SUMMARY {label}: without {}/{n}, with {}/{n} (cases meeting it on every rep)",
            meeting(0),
            meeting(1),
            n = in_group().count(),
        );
    }
    for (case, added) in TYPE_LINE_CASES.iter().zip(&added) {
        if !added.is_empty() {
            println!(
                "TYPES SUMMARY type words added to the query of {:?}: {added:?}",
                case.message
            );
        }
    }
    println!(
        "TYPES SUMMARY mean prompt: without {} tokens, with {} tokens",
        prompt_tokens[0] / runs.max(1),
        prompt_tokens[1] / runs.max(1),
    );
    println!(
        "TYPES SUMMARY mean generation over the {same_decision_runs} runs where both arms \
         decided alike: without {} ms ({} tokens generated), with {} ms ({} tokens generated)",
        same_decision_elapsed[0].as_millis() / u128::from(same_decision_runs.max(1)),
        same_decision_completion_tokens[0] / u64::from(same_decision_runs.max(1)),
        same_decision_elapsed[1].as_millis() / u128::from(same_decision_runs.max(1)),
        same_decision_completion_tokens[1] / u64::from(same_decision_runs.max(1)),
    );

    for (index, case) in TYPE_LINE_CASES.iter().enumerate() {
        match case.group {
            Group::BareType => {
                assert_eq!(
                    clarified[index][0], REPS,
                    "{:?} no longer clarifies without the type line, so the line does not \
                     decide it: ask again whether the line earns its cost",
                    case.message
                );
                assert_eq!(
                    met[index][1], REPS,
                    "{:?} names only a type and must route as expected with the type named",
                    case.message
                );
            }
            Group::KnownType => assert_eq!(
                routed[index][1], REPS,
                "{:?} names a known type and must route with the type named",
                case.message
            ),
            Group::Unrelated => {
                if case.expect.is_some() {
                    assert_eq!(
                        met[index][1], REPS,
                        "{:?} was never in doubt and must decide as expected with its type \
                         named (without the line: {} of {REPS})",
                        case.message, met[index][0]
                    );
                    assert_eq!(
                        reworded[index], 0,
                        "{:?} was never in doubt, and naming its type changed the query \
                         Stage 1 wrote for it",
                        case.message
                    );
                }
                assert!(
                    added[index].is_empty(),
                    "naming a type to Stage 1 put {:?} into the query for {:?}, which does \
                     not mention it",
                    added[index],
                    case.message
                );
            }
        }
    }
}

/// Requests to put a question down for a person so that it waits for them,
/// with the task it blocks. Stage 1 must write a query that names the thing
/// being created (a task, a question for someone), not the subject the
/// question happens to be about. Printed, three times each, with two controls
/// that must keep their wording.
#[tokio::test]
#[ignore = "requires the locked native GGUF on disk"]
async fn stage1_reformulation_for_a_question_put_down_for_someone() {
    let engine = load_engine();
    let messages = [
        "I can't carry on with Write the migration guide until Anoop says whether it covers the v1 export format or only v2. Put his question down so it waits for him, not for me.",
        "I need Priya to confirm the API rate limit before I can finish the SDK docs. Put her question where she'll see it.",
        "Leave a question for Marcus about which database region we picked; the deploy checklist is stuck until he answers.",
        "Ask Dana whether legal approved the launch copy. I'm blocked on the press release until she replies.",
        "Write down a question for the design lead about the logo usage; it blocks the brand page.",
        "File a bug: export fails on empty tables",
        "Record a chore: rotate the staging keys",
    ];
    for message in messages {
        for rep in 0..3 {
            let decision = run_stage1(&engine, message).await;
            println!(
                "QTASK[{rep}] {:?} -> {decision:?}",
                message.chars().take(48).collect::<String>()
            );
        }
    }
}

/// Requests that dictate the words to write lead with Commenting on a Node:
/// Stage 1's query, then retrieval, then the lead `agent_loop`'s `route`
/// takes from it. Stage 1 copies the dictated words into the query ("answer
/// it for me: yes, we'll look at it again in Q3 if mobile still needs
/// batching" kept the answer), and those words rank the skills of the
/// record's own subject: Graph Editing once led that request and the agent
/// wrote the answer onto the decision. Every wording of the `route_query`
/// text measured that kept the words out also broke the compound split and
/// the type-line guards above, so the query is read by its shape in
/// retrieval instead (`routing::is_reply_shaped`). The query is printed, so a
/// change in what Stage 1 writes shows here.
#[tokio::test]
#[ignore = "requires the locked native GGUF and nomic-embed-text-v1.5 on disk"]
async fn stage1_dictated_replies_lead_with_the_commenting_skill() {
    let Some((embedding_service, node_service, _tmp)) =
        seed_and_embed_registry(seed_skill_nodes()).await
    else {
        return;
    };
    let engine = load_engine();
    let messages = [
        "Someone left a question in the comments on our decision that a GraphQL API won't be built. Answer it for me: yes, we'll look at it again in Q3 if mobile still needs batching.",
        "Reply to Dana's comment on the rollout plan and tell her we're shipping on the 14th.",
        "Answer the question in the comments on the hiring plan and say the two backend roles open in March if the budget is approved.",
    ];
    let mut failures = Vec::new();
    for message in messages {
        for rep in 0..3 {
            let decision = run_stage1(&engine, message).await;
            println!(
                "DICTATED[{rep}] {:?} -> {decision:?}",
                message.chars().take(48).collect::<String>()
            );
            let Some(RouteDecision::Query(query)) = decision else {
                failures.push(format!(
                    "{message:?}: expected route_query, got {decision:?}"
                ));
                continue;
            };
            let candidates = routed_candidates(&embedding_service, &node_service, &query).await;
            let lead = leading_tool_bearing_candidate(&candidates).map(|c| c.name.clone());
            if lead.as_deref() != Some("Commenting on a Node") {
                failures.push(format!(
                    "{message:?}: query {query:?} leads with {lead:?}, not Commenting on a Node"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
