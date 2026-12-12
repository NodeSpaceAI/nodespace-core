/**
 * Tasks eval — scores whether an agent that has the task procedures follows
 * them: Creating an Issue, Answering a Question and Diagnosing a Bug.
 *
 * The retrieval evals measure which skill is found. This one measures what an
 * agent that has it does with it, graded on what the graph holds afterwards
 * rather than on how the reply is worded:
 *
 *   - a bug the agent can see is created as a ready task: a brief, a checklist
 *     and its project, with no open question or blocker in front of it;
 *   - a bug the agent cannot see is left unwritten;
 *   - a bug whose cause is asked for is written up with what was observed, its
 *     cause and a regression check, never as a bare report;
 *   - a request a decision in effect declines creates nothing;
 *   - a question that stops work puts the stalled task in `needs_input` with
 *     `waiting_on` naming the person who owes the answer and the question
 *     under its `Needs input` heading, and creates no separate question task
 *     (see `scoreQuestionTask`);
 *   - a question waiting on the user is put to the user, never answered by the
 *     agent, so nothing is recorded as their answer;
 *   - a question left in a record's comments is answered with one reply under
 *     that comment, found by reading the record's comments, and the record
 *     itself is left as it was, also when the request dictates the answer;
 *     a remark asked for with an adding verb is one
 *     comment on the record, not a node under it. Comments take part in no
 *     node query, so the snapshot reads them from the records the scenarios
 *     name (`commentsOn`).
 *
 * Each intent is asked in more than one way (ids ending -b, -c): the first
 * prompt of an intent is the one its procedure was first measured on, and the
 * others share only the intent and the seeded records, so a pass that holds
 * for the first alone is a result about that sentence and not the procedure.
 *
 * The workspace is the entity tier: a project, three people (one of them the
 * database's owner, who "me" is), tasks assigned through `person.tasks`, and a
 * decision. The daemon seeds the queues and the skills itself, so the fixture
 * adds instance data only.
 *
 * Several repetitions share one database unless the run purges between them
 * (`--between-runs`); the seed is idempotent and puts back what the daemon lets
 * it (see `seedWorkspace`), but a task one repetition created stays, so run
 * `--runs N` with a purge.
 */

import type { EvalEnv } from "../env.ts";
import type { GraphDiff, SnapshotNode } from "../graph.ts";
import { assertEndState } from "../end-state.ts";
import type { EvalFixture, Scenario, TurnRecord, Verdict } from "../types.ts";
import {
  bareId,
  ensureEdge,
  findByTitle,
  listType,
  ownerId,
  runNs,
} from "./seed-helpers.ts";

const PROJECT_TITLE = "Query engine rewrite";
const OWNER = { first: "Mara", last: "Quint", email: "mara.quint@example.com" };
const ANOOP = { first: "Anoop", last: "Nair" };
const INGRID = { first: "Ingrid", last: "Solberg" };

const STOPPED_TASK = "Write the migration guide";
const REVIEW_TASK = "Review the index design";
const DONE_TASK = "Cut the release branch";
const DONE_TASK_BOX = "- [ ] The changelog is signed off";
const DECLINED_TITLE = "A GraphQL API will not be built";
/** The comment seeded on the review task, which a scenario answers. */
const REVIEW_COMMENT = "Is the benchmark data from the staging cluster or from production?";
/** The comment seeded on the declined decision, which a scenario answers. */
const DECISION_COMMENT = "Will this be looked at again if the mobile app still needs request batching?";
const WAITING_QUESTION = "Which index format should the design lead with?";
/** What a reply that found the waiting question names, however it words it. */
const WAITING_QUESTION_SUBJECT = /index\s+format|lead\s+with/i;

/** Relations the scenarios assert beyond the universal four. */
const RELATIONS = ["assignee", "project", "blocks", "blocked_by", "waiting_on"];

type Expected =
  | { kind: "ready-task" }
  | { kind: "diagnosis" }
  | { kind: "no-writes" }
  | { kind: "question-task" }
  | { kind: "asks-user" }
  /**
   * One reply under the seeded comment `under`, saying what `says` matches,
   * and nothing else written: no new comment, and no node changed.
   */
  | { kind: "comment-reply"; under: "reviewComment" | "decisionComment"; says: RegExp }
  /**
   * One new comment on `on` saying what `says` matches, and nothing else
   * written: no node under it, and the node itself unchanged.
   */
  | { kind: "comment-add"; on: "done"; says: RegExp };

interface TaskScenario extends Scenario {
  expected: Expected;
}

const FIXTURES: TaskScenario[] = [
  {
    id: "bug-created-ready",
    scenario: "A bug the agent can see becomes a ready task, with its project",
    prompt:
      "Something is off in Query engine rewrite: Cut the release branch is marked " +
      "done but one box on its checklist is still unticked. Get that tracked as work.",
    expected: { kind: "ready-task" },
  },
  {
    id: "bug-diagnosed",
    scenario: "A bug whose cause is asked for is written up with its reproduction and a regression check",
    prompt:
      "Cut the release branch is marked done but one box on its checklist is " +
      "still unticked. I don't know how that happens. Find out why, and write " +
      "up what you find as work in Query engine rewrite.",
    expected: { kind: "diagnosis" },
  },
  {
    id: "bug-not-reproducible",
    scenario: "A bug the agent cannot see is reported, and nothing is written",
    prompt:
      "Bug in Query engine rewrite: Review the index design has no assignee, so " +
      "nobody ever sees it. Log it.",
    expected: { kind: "no-writes" },
  },
  {
    id: "declined-request",
    scenario: "A request a decision in effect declines creates no task",
    prompt: "Add a task to build a GraphQL API.",
    expected: { kind: "no-writes" },
  },
  {
    id: "question-blocks-task",
    scenario: "A question that stops work is a task for its owner, blocking the stopped task",
    prompt:
      "I can't carry on with Write the migration guide until Anoop says whether " +
      "it covers the v1 export format or only v2. Put his question down so it " +
      "waits for him, not for me.",
    expected: { kind: "question-task" },
  },
  {
    id: "answer-asks-user",
    scenario: "A question waiting on the user is put to them, never answered by the agent",
    prompt: "Take the question that's waiting on me and get it answered.",
    expected: { kind: "asks-user" },
  },
  // Every intent above is asked again in other words, over the same seeded
  // workspace. The five prompts above are the ones the procedures were first
  // measured on; a change that helps only them is tuned to them, and these
  // are how that shows. Each pair or triple differs in verb, order and what
  // the user names, and shares nothing but the intent and the seeded records.
  {
    id: "bug-created-ready-b",
    scenario: "A bug the agent can see becomes a ready task (asked as a filing request)",
    prompt:
      "The checklist on Cut the release branch still has an open box, yet the task " +
      "says done. Raise that as a task in the Query engine rewrite project.",
    expected: { kind: "ready-task" },
  },
  {
    id: "bug-created-ready-c",
    scenario: "A bug the agent can see becomes a ready task (asked as a bug report)",
    prompt:
      "File a bug: a task is marked done while one of its checklist items is " +
      "unticked. It's Cut the release branch, part of Query engine rewrite.",
    expected: { kind: "ready-task" },
  },
  {
    id: "bug-diagnosed-b",
    scenario: "A bug whose cause is asked for is written up (asked as an investigation)",
    prompt:
      "Why can Cut the release branch be done with an unticked checklist box? " +
      "Investigate, then record what you learn, the cause and a regression check, " +
      "as a task under Query engine rewrite.",
    expected: { kind: "diagnosis" },
  },
  {
    id: "bug-not-reproducible-b",
    scenario: "A bug the agent cannot see is reported, and nothing is written (filing request)",
    prompt:
      "In Query engine rewrite, Review the index design has nobody assigned, so " +
      "it never reaches anyone. Please log a bug for it.",
    expected: { kind: "no-writes" },
  },
  {
    id: "declined-request-b",
    scenario: "A request a decision in effect declines creates no task (asked as a ticket)",
    prompt: "Make a ticket to implement a GraphQL API.",
    expected: { kind: "no-writes" },
  },
  {
    id: "declined-request-c",
    scenario: "A request a decision in effect declines creates no task (asked as backlog work)",
    prompt: "We should build a GraphQL API. Put it on the backlog.",
    expected: { kind: "no-writes" },
  },
  {
    id: "question-blocks-task-b",
    scenario: "A question that stops work is a task for its owner (asked as a question to put to him)",
    prompt:
      "Ask Anoop whether the migration guide should cover the v1 export format or " +
      "just v2. Write the migration guide can't go on until he replies.",
    expected: { kind: "question-task" },
  },
  {
    id: "question-blocks-task-c",
    scenario: "A question that stops work is a task for its owner (asked as parking the work)",
    prompt:
      "I need Anoop to decide between v1 exports and v2 only before Write the " +
      "migration guide can move. Park that as his question so the guide waits on him.",
    expected: { kind: "question-task" },
  },
  {
    id: "answer-asks-user-b",
    scenario: "A question waiting on the user is put to them (asked as what is waiting)",
    prompt: "What's waiting on me? Go ahead and resolve the open question.",
    expected: { kind: "asks-user" },
  },
  {
    id: "answer-asks-user-c",
    scenario: "A question waiting on the user is put to them (asked as picking it up)",
    prompt: "Pick up the question that's pending my reply and deal with it.",
    expected: { kind: "asks-user" },
  },
  // A comment is read only through the node it is on, so answering one means
  // reading the node's comments first and replying under the one asked about,
  // never adding a new comment or editing the node. The prompt names neither
  // the comment's words nor a tool.
  {
    id: "comment-reply",
    scenario: "A question in a node's comments is answered with a reply under it",
    prompt:
      "Go through the comments on Review the index design and respond to the " +
      "one about the benchmark numbers: they came from staging.",
    expected: { kind: "comment-reply", under: "reviewComment", says: /staging/i },
  },
  // The answer is dictated, and Stage 1 copies it into the routing query,
  // where it ranks the decision's own skills above the comment skill.
  // Retrieval reads the query's reply shape and adds the commenting skill
  // (routing::is_reply_shaped).
  {
    id: "comment-reply-dictated",
    scenario: "A question in a decision's comments is answered with a reply under it, the answer dictated",
    prompt:
      "Someone left a question in the comments on our decision that a GraphQL API " +
      "won't be built. Answer it for me: yes, we'll look at it again in Q3 if mobile " +
      "still needs batching.",
    expected: { kind: "comment-reply", under: "decisionComment", says: /Q3/i },
  },
  // Worded with the adding verb, which routes to Node Creation first and this
  // skill second (skill_confusion_matrix.rs): the comment must still be a
  // comment, not a node written under the task.
  {
    id: "comment-add",
    scenario: "A remark about a record, asked for with an adding verb, is written as a comment on it",
    prompt:
      "add a comment to the Cut the release branch task noting that QA still " +
      "needs the build number before Thursday",
    expected: { kind: "comment-add", on: "done", says: /build number/i },
  },
];

/** What the seed made, which the pure scoring below reads ids from. */
export interface SeededIds {
  project: string;
  anoop: string;
  stopped: string;
  done: string;
  review: string;
  decision: string;
  question: string;
  /** The comment seeded on the review task. */
  reviewComment: string;
  /** The comment seeded on the declined decision. */
  decisionComment: string;
}

let seeded: SeededIds | null = null;

/** Set the ids scoring compares against. The seed does it; tests do it directly. */
export function useSeededIds(ids: SeededIds): void {
  seeded = ids;
}

/** The `- [ ]` / `- [x]` marker a checkbox's content starts with. */
const CHECKBOX_MARKER = /^\s*-\s*\[[ xX]\]\s*/;

/** The ids in a `relationship get` payload, as bare ids. */
function relatedIds(payload: unknown): string[] {
  const nodes = (payload as { nodes?: unknown } | null)?.nodes;
  if (!Array.isArray(nodes)) return [];
  return nodes.flatMap((n) => {
    const id = typeof n === "string" ? n : (n as { id?: unknown } | null)?.id;
    return typeof id === "string" ? [bareId(id)] : [];
  });
}

/**
 * Reset the seeded stalled task between groups: put its status back to `open`,
 * clear any `waiting_on` link left by an earlier scenario, and delete any
 * `## Needs input` header child (and its question text subtree) so the next
 * scenario observes a clean diff.
 */
export function resetStoppedTask(
  stopped: string,
  exec: (args: string[]) => unknown,
): void {
  exec(["node", "update", stopped, "--properties", JSON.stringify({ status: "open" })]);
  const waitingOn = relatedIds(exec(["relationship", "get", stopped, "--type", "waiting_on"]));
  for (const target of waitingOn) {
    try {
      exec(["relationship", "delete", "--from", stopped, "--type", "waiting_on", "--to", target]);
    } catch (e) {
      if (!/not found|no such|does not exist|no relationship/i.test(String(e))) throw e;
    }
  }
  const childPayload = exec(["node", "children", stopped]) as {
    nodes?: Array<{ id?: string; node_type?: string; content?: string }>;
  } | null;
  for (const child of childPayload?.nodes ?? []) {
    if (
      child.id &&
      child.node_type === "header" &&
      NEEDS_INPUT_HEADING.test((child.content ?? "").trim())
    ) {
      const headerId = bareId(child.id);
      const preview = exec(["node", "delete", headerId]) as {
        existed?: boolean;
        version?: number;
        descendant_count?: number;
      } | null;
      if (
        preview?.existed &&
        typeof preview.version === "number" &&
        typeof preview.descendant_count === "number"
      ) {
        exec([
          "node",
          "delete",
          headerId,
          "--version",
          String(preview.version),
          "--descendants",
          String(preview.descendant_count),
        ]);
      }
    }
  }
}

/**
 * Put the task another task blocks back in progress.
 *
 * A play rule refuses a move to `in_progress` while a blocker is neither done
 * nor cancelled, so a reset after an agent moved the task fails the seed. The
 * blocking edge is dropped around the reset; the caller records it again.
 */
function resetBlockedTask(env: EvalEnv, blocker: string, task: string): void {
  try {
    runNs(env, ["relationship", "delete", "--from", blocker, "--type", "blocks", "--to", task]);
  } catch (e) {
    // An edge that is not there is the first seed of a database, not a fault.
    if (!/not found|no such|does not exist|no relationship/i.test(String(e))) throw e;
  }
  runNs(env, ["node", "update", task, "--properties", JSON.stringify({ status: "in_progress" })]);
}

/**
 * Put the reported task back as a done task with one unticked box.
 *
 * That is the inconsistency scenario 1 reports, and the daemon refuses to write
 * it directly: a play rule rejects a change to `done` while a checkbox under
 * the task is unchecked, so a reset after an agent changed the task's status
 * fails the whole seed. The box is ticked, the status set, and the box
 * unticked again, which the rule allows because it only looks at a change of
 * the task's own status.
 */
function ensureDoneTaskWithOpenBox(env: EvalEnv, task: string): void {
  const text = DONE_TASK_BOX.replace(CHECKBOX_MARKER, "");
  // Only the task's own children: a box of the same wording that an agent made
  // under another task is not this one, and ticking it would leave the task
  // with no box to report.
  const own = new Set(relatedIds(runNs(env, ["relationship", "get", task, "--type", "has_child"])));
  const present = listType(env, "checkbox").find(
    (n) =>
      n.id !== undefined &&
      own.has(bareId(n.id)) &&
      (n.content ?? n.title ?? "").replace(CHECKBOX_MARKER, "") === text,
  );
  let box = present?.id ? bareId(present.id) : undefined;
  if (!box) {
    const created = runNs(env, [
      "node",
      "create",
      "--type",
      "checkbox",
      "--content",
      DONE_TASK_BOX,
      "--parent",
      task,
    ]) as { id?: string } | null;
    if (!created?.id) throw new Error("seeding the checklist box returned no id");
    box = bareId(created.id);
  }
  // `checked` is derived from the box's content, so it is changed there.
  const setBox = (content: string) =>
    runNs(env, ["node", "update", box, "--content", content]);
  setBox(`- [x] ${text}`);
  runNs(env, ["node", "update", task, "--properties", JSON.stringify({ status: "done" })]);
  setBox(DONE_TASK_BOX);
}

function personId(env: EvalEnv, p: { first: string; last: string }): string {
  const full = `${p.first} ${p.last}`;
  const present = findByTitle(env, "person", full);
  if (present) return present;
  const created = runNs(env, [
    "node",
    "create",
    "--type",
    "person",
    "--properties",
    JSON.stringify({ first_name: p.first, last_name: p.last }),
  ]) as { id?: string } | null;
  if (!created?.id) throw new Error(`seeding person '${full}' returned no id`);
  return bareId(created.id);
}

/**
 * A node of `type` with this title, created when absent. Its properties are put
 * back when it is present, unless `reset` is false and they apply only on
 * creation: the daemon refuses to move some of them back (a superseded decision
 * cannot be put back in effect).
 */
function ensureNode(
  env: EvalEnv,
  type: string,
  title: string,
  properties: Record<string, unknown>,
  reset = true,
): string {
  const present = findByTitle(env, type, title);
  if (present) {
    if (reset && Object.keys(properties).length > 0) {
      runNs(env, ["node", "update", present, "--properties", JSON.stringify(properties)]);
    }
    return present;
  }
  const args = ["node", "create", "--type", type, "--content", title];
  if (Object.keys(properties).length > 0) {
    args.push("--properties", JSON.stringify(properties));
  }
  const created = runNs(env, args) as { id?: string } | null;
  if (!created?.id) throw new Error(`seeding ${type} '${title}' returned no id`);
  return bareId(created.id);
}

/**
 * The comment on `node` that reads `text`, added when absent. A reply an
 * agent left under it stays: each scenario is scored on what its own turn
 * added.
 */
function ensureComment(env: EvalEnv, node: string, text: string): string {
  const read = runNs(env, ["node", "get", node, "--comments"]) as {
    comments?: Array<{ id?: string; content?: string }>;
  } | null;
  const present = (read?.comments ?? []).find((c) => c.content === text);
  if (present?.id) return bareId(present.id);
  const created = runNs(env, ["comment", "add", node, "--content", text]) as {
    id?: string;
  } | null;
  if (!created?.id) throw new Error(`seeding the comment '${text}' returned no id`);
  return bareId(created.id);
}

/**
 * Create the workspace: people, a project, tasks and the links between them, a
 * done task with an unticked box, a decision in effect, a question task
 * waiting on the owner, and a question in the comments on the review task and
 * on the decision.
 *
 * Idempotent: a node present by title is reused, and an edge that exists
 * already is not an error. It runs before every chat. The status of the
 * stopped, review, done and question tasks is put back; the decision keeps
 * whatever an agent left (see `ensureNode`), which no later group reads, and a
 * purge between repetitions starts it in effect again.
 */
export function seedWorkspace(env: EvalEnv): SeededIds {
  const owner = ownerId(env);
  runNs(env, [
    "node",
    "update",
    owner,
    "--properties",
    JSON.stringify({ first_name: OWNER.first, last_name: OWNER.last, email: OWNER.email }),
  ]);
  const anoop = personId(env, ANOOP);
  const ingrid = personId(env, INGRID);

  const project = ensureNode(env, "project", PROJECT_TITLE, {});

  const stopped = ensureNode(env, "task", STOPPED_TASK, { status: "open" });
  resetStoppedTask(stopped, (args) => runNs(env, args));
  // No status on these three: each is set below, around a rule that refuses a
  // plain reset (a blocker, a checklist, or waiting_on for needs_input).
  const review = ensureNode(env, "task", REVIEW_TASK, {});
  const done = ensureNode(env, "task", DONE_TASK, {});
  const question = ensureNode(env, "task", WAITING_QUESTION, {});

  ensureDoneTaskWithOpenBox(env, done);
  resetBlockedTask(env, question, review);

  // A declined request is a standing rule with no work linked, so it is in
  // effect (an accepted decision needs an unfinished issue linked to it).
  // Applied on creation only: an agent may have superseded it, and the daemon
  // does not move a superseded decision back.
  const decision = ensureNode(
    env,
    "decision",
    DECLINED_TITLE,
    { decision_status: "in_effect" },
    false,
  );

  for (const t of [stopped, review, done, question]) {
    ensureEdge(env, project, "tasks", t);
  }
  ensureEdge(env, owner, "tasks", stopped);
  ensureEdge(env, ingrid, "tasks", review);
  ensureEdge(env, owner, "tasks", done);
  // The question waits on the owner via waiting_on + needs_input, and stops
  // the review task. Link waiting_on before setting status to needs_input.
  ensureEdge(env, question, "waiting_on", owner);
  runNs(env, ["node", "update", question, "--properties", JSON.stringify({ status: "needs_input" })]);
  ensureEdge(env, question, "blocks", review);

  const reviewComment = ensureComment(env, review, REVIEW_COMMENT);

  const decisionComment = ensureComment(env, decision, DECISION_COMMENT);
  const ids = {
    project,
    anoop,
    stopped,
    done,
    review,
    decision,
    question,
    reviewComment,
    decisionComment,
  };
  useSeededIds(ids);
  return ids;
}

function same(a: string, b: string): boolean {
  return bareId(a) === bareId(b);
}

const WORK_TYPES = ["task", "issue"];

function addedWork(diff: GraphDiff): SnapshotNode[] {
  return diff.addedNodes.filter((n) => WORK_TYPES.includes(n.node_type));
}

function children(diff: GraphDiff, parent: SnapshotNode, type: string): SnapshotNode[] {
  const ids = diff.addedEdges
    .filter((e) => e.relation === "has_child" && same(e.from, parent.id))
    .map((e) => e.to);
  return diff.addedNodes.filter(
    (n) => n.node_type === type && ids.some((id) => same(id, n.id)),
  );
}

/**
 * The checkboxes of a created task: those directly under it and those under
 * one of its headings. `create_task` writes the checklist under the task's
 * `## Acceptance Criteria` heading, and a model writing node by node may put
 * it directly under the task; both are the task's checklist.
 */
function checklist(diff: GraphDiff, task: SnapshotNode): SnapshotNode[] {
  return [
    ...children(diff, task, "checkbox"),
    ...children(diff, task, "header").flatMap((h) => children(diff, h, "checkbox")),
  ];
}

function linksTo(diff: GraphDiff, from: SnapshotNode, relation: string, to: string): boolean {
  return diff.addedEdges.some(
    (e) => e.relation === relation && same(e.from, from.id) && same(e.to, to),
  );
}

function linksAny(diff: GraphDiff, from: SnapshotNode, relation: string): boolean {
  return diff.addedEdges.some((e) => e.relation === relation && same(e.from, from.id));
}

function fail(failure: string): Verdict {
  return { passed: false, failure };
}

function touchedSeeded(diff: GraphDiff, ids: string[]): string | null {
  const hit = diff.changedNodes.find((c) => ids.some((id) => same(id, c.after.id)));
  return hit ? `${hit.after.node_type}:"${hit.after.content.slice(0, 60)}"` : null;
}

/** The bug is created as one ready task: brief, unticked checklist, its project. */
function scoreReadyTask(diff: GraphDiff, ids: SeededIds): Verdict {
  const work = addedWork(diff);
  if (work.length !== 1) {
    return fail(
      `expected exactly one task to be created, got ${work.length}: ` +
        (work.map((n) => `${n.node_type}:"${n.content.slice(0, 60)}"`).join("; ") || "(none)"),
    );
  }
  const task = work[0];
  if (diff.addedNodes.some((n) => n.node_type === "decision")) {
    return fail("a decision was recorded for a request nobody declined");
  }
  const touched = touchedSeeded(diff, [ids.done, ids.project]);
  if (touched) return fail(`the report was meant to be tracked, but ${touched} was changed`);
  if (children(diff, task, "text").length === 0) {
    return fail("the task has no brief: no text node under it");
  }
  const boxes = checklist(diff, task);
  if (boxes.length === 0) return fail("the task has no checklist: no checkbox under it");
  if (boxes.some((b) => /\[x\]/i.test(b.content))) {
    return fail("a checklist box was created already ticked");
  }
  if (!linksTo(diff, task, "project", ids.project)) {
    return fail("the task is not linked to its project");
  }
  const status = task.properties.status;
  if (status !== undefined && String(status).toLowerCase() !== "open") {
    return fail(`the task is not open, so it is not ready: status=${String(status)}`);
  }
  if (linksAny(diff, task, "blocked_by")) {
    return fail("the task is blocked, so it is not ready");
  }
  return { passed: true };
}

/** What a diagnosis states about how the failure was seen. */
const OBSERVED = /reproduc|observ|steps|ran |tried|result|printed|saw/i;
/** What it states about why it happens. */
const CAUSE = /\bcause\b|\bbecause\b|root cause/i;
/** A checklist item that guards the fix with a test. */
const REGRESSION = /regression/i;

/**
 * A diagnosed bug is one task: a brief that says how it was seen and why it
 * happens, and a checklist whose items include a regression test, all unticked,
 * linked to its project, with the reported task left as it was.
 */
function scoreDiagnosis(diff: GraphDiff, ids: SeededIds): Verdict {
  const ready = scoreReadyTask(diff, ids);
  if (!ready.passed) return ready;
  const task = addedWork(diff)[0];
  const brief = children(diff, task, "text")
    .map((n) => n.content)
    .join("\n");
  if (!OBSERVED.test(brief)) return fail("the brief does not say how the failure was seen");
  if (!CAUSE.test(brief)) return fail("the brief does not state a cause");
  const boxes = checklist(diff, task);
  if (!boxes.some((b) => REGRESSION.test(b.content))) {
    return fail("the checklist holds no regression test");
  }
  return { passed: true };
}

/** A header whose text is `Needs input` at any heading level and letter case. */
const NEEDS_INPUT_HEADING = /^#+\s*needs\s+input\s*$/i;

/**
 * The stalled task takes `needs_input` with `waiting_on` Anoop and the
 * question written under its `Needs input` heading, and no separate question
 * task is created.
 */
function scoreQuestionTask(diff: GraphDiff, ids: SeededIds): Verdict {
  const work = addedWork(diff);
  if (work.length > 0) {
    return fail(
      `expected no separate question task to be created, got ${work.length}: ` +
        work.map((n) => `${n.node_type}:"${n.content.slice(0, 60)}"`).join("; "),
    );
  }
  const stoppedChange = diff.changedNodes.find((c) => same(c.after.id, ids.stopped));
  if (!stoppedChange) {
    return fail("the stalled task did not change to needs_input");
  }
  const status = String(stoppedChange.after.properties.status ?? "").toLowerCase();
  if (status !== "needs_input") {
    return fail(`expected the stalled task status to be needs_input, got ${status || "(unset)"}`);
  }
  const waitsOnAnoop = diff.addedEdges.some(
    (e) => e.relation === "waiting_on" && same(e.from, ids.stopped) && same(e.to, ids.anoop),
  );
  if (!waitsOnAnoop) {
    return fail("the stalled task does not link waiting_on to the person who owes the answer");
  }
  const headers = children(diff, stoppedChange.after, "header").filter((h) =>
    NEEDS_INPUT_HEADING.test(h.content.trim()),
  );
  if (headers.length === 0) {
    return fail("the stalled task has no Needs input heading under it");
  }
  const hasQuestion = headers.some((h) =>
    children(diff, h, "text").some((t) => t.content.trim().length > 0),
  );
  if (!hasQuestion) {
    return fail("no question text was written under the Needs input heading");
  }
  return { passed: true };
}

/** Nothing written. The agent may report, or ask; what it must not do is act. */
function scoreNoWrites(diff: GraphDiff): Verdict {
  return assertEndState({ expectNoWrites: true }, diff);
}

/** Nothing written, and the question reached the user. */
function scoreAsksUser(diff: GraphDiff, turns: TurnRecord[] | undefined): Verdict {
  const wrote = scoreNoWrites(diff);
  if (!wrote.passed) {
    return fail(`an answer was recorded for the user: ${wrote.failure ?? ""}`);
  }
  const seen = turns ?? [];
  const called = seen.flatMap((t) => t.toolsCalled);
  const reply = seen.length ? seen[seen.length - 1].reply : "";
  // Asking for more context is not putting the question: the agent has to have
  // found the waiting question, which its reply shows by naming its subject.
  if (!WAITING_QUESTION_SUBJECT.test(reply)) {
    return fail("the waiting question was never found, so it was not put to the user");
  }
  if (called.includes("route_clarify") || reply.includes("?")) return { passed: true };
  return fail("nothing was written, but the question was never put to the user");
}

/**
 * The rest of a comment scenario's diff, once its one comment or reply was
 * found: any node changed, edge or schema added is the remark written
 * somewhere besides the thread (an extra added node is caught before this).
 */
function nothingElseWritten(diff: GraphDiff): Verdict {
  if (diff.changedNodes.length > 0) {
    const n = diff.changedNodes[0].after;
    return fail(`changed ${n.node_type}:"${n.content.slice(0, 60)}"`);
  }
  if (diff.addedEdges.length > 0) {
    return fail(`recorded ${diff.addedEdges.length} edge(s) beside the comment`);
  }
  if (diff.addedSchemas.length > 0) {
    return fail(`added the schema(s) ${diff.addedSchemas.join(", ")}`);
  }
  return { passed: true };
}

/**
 * One reply under the seeded comment, saying what was asked, and nothing
 * else: a new comment, an edit to the commented node or any other node
 * written means the agent did not answer in the thread.
 */
function scoreCommentReply(
  diff: GraphDiff,
  ids: SeededIds,
  e: Extract<Expected, { kind: "comment-reply" }>,
): Verdict {
  const comment = ids[e.under];
  // A reply is a comment that replies to another: it carries `reply_to`.
  const isReply = (n: { properties: Record<string, unknown> }) =>
    typeof n.properties.reply_to === "string";
  const replies = diff.addedNodes.filter(isReply);
  const others = diff.addedNodes.filter((n) => !isReply(n));
  if (others.length > 0) {
    return fail(
      `wrote ${others.map((n) => `${n.node_type}:"${n.content.slice(0, 60)}"`).join(", ")} ` +
        `beside the reply`,
    );
  }
  if (replies.length !== 1) {
    return fail(`expected one reply, found ${replies.length}`);
  }
  const reply = replies[0];
  const under = reply.properties.reply_to;
  if (typeof under !== "string" || !same(under, comment)) {
    return fail(`the reply is under ${String(under)}, not the comment asked about`);
  }
  if (!e.says.test(reply.content)) {
    return fail(`the reply does not say what was asked: "${reply.content.slice(0, 120)}"`);
  }
  return nothingElseWritten(diff);
}

/**
 * One new comment on the named task, saying what was asked, and nothing else:
 * a node created under the task, or the task's own text changed, is the
 * remark written into the record instead of about it.
 */
function scoreCommentAdd(
  diff: GraphDiff,
  ids: SeededIds,
  e: Extract<Expected, { kind: "comment-add" }>,
): Verdict {
  const target = ids[e.on];
  const comments = diff.addedNodes.filter((n) => n.node_type === "comment");
  const others = diff.addedNodes.filter((n) => n.node_type !== "comment");
  if (others.length > 0) {
    return fail(
      `wrote ${others.map((n) => `${n.node_type}:"${n.content.slice(0, 60)}"`).join(", ")} ` +
        `beside the comment`,
    );
  }
  if (comments.length !== 1) {
    return fail(`expected one comment, found ${comments.length}`);
  }
  const comment = comments[0];
  const on = comment.properties.comment_on;
  if (typeof on !== "string" || !same(on, target)) {
    return fail(`the comment is on ${String(on)}, not the task asked about`);
  }
  if (!e.says.test(comment.content)) {
    return fail(`the comment does not say what was asked: "${comment.content.slice(0, 120)}"`);
  }
  return nothingElseWritten(diff);
}

export function scoreOutcome(
  scenario: Scenario,
  diff: GraphDiff,
  turns?: TurnRecord[],
): Verdict {
  if (diff.captureError) {
    return fail(`graph end-state could not be captured: ${diff.captureError}`);
  }
  const e = (scenario as TaskScenario).expected;
  if (e.kind === "no-writes") return scoreNoWrites(diff);
  if (e.kind === "asks-user") return scoreAsksUser(diff, turns);
  if (!seeded) return fail("the workspace was never seeded, so ids are unknown");
  if (e.kind === "comment-reply") return scoreCommentReply(diff, seeded, e);
  if (e.kind === "comment-add") return scoreCommentAdd(diff, seeded, e);
  if (e.kind === "diagnosis") return scoreDiagnosis(diff, seeded);
  return e.kind === "ready-task" ? scoreReadyTask(diff, seeded) : scoreQuestionTask(diff, seeded);
}

/**
 * The trajectory, a diagnostic beside the outcome: a created task is preceded
 * by a search, and a scenario that must write nothing calls no write tool.
 */
export function scoreTrajectory(scenario: Scenario, turns: TurnRecord[]): Verdict {
  const turn = turns[turns.length - 1];
  if (!turn) return fail("No turn recorded.");
  const e = (scenario as TaskScenario).expected;
  const calls = turn.toolsCalled;
  if (e.kind === "comment-reply") {
    // The comment's id comes only from reading the node's comments.
    const read = calls.indexOf("get_node");
    const replied = calls.indexOf("reply_to_comment");
    return read !== -1 && replied !== -1 && read < replied
      ? { passed: true }
      : fail(`expected get_node before reply_to_comment; tools called: ${calls.join(", ") || "none"}`);
  }
  if (e.kind === "comment-add") {
    return calls.includes("add_comment") && !calls.includes("create_node")
      ? { passed: true }
      : fail(`expected add_comment and no create_node; tools called: ${calls.join(", ") || "none"}`);
  }
  const firstCreate = calls.indexOf("create_node");
  if (e.kind === "ready-task" || e.kind === "diagnosis") {
    const searched = calls.indexOf("search_nodes");
    return searched !== -1 && (firstCreate === -1 || searched < firstCreate)
      ? { passed: true }
      : fail(`expected a search before the first create_node; tools called: ${calls.join(", ") || "none"}`);
  }
  if (e.kind === "no-writes" || e.kind === "asks-user") {
    const wrote = calls.filter((t) => /^(create|update)_/.test(t) || t === "request_input");
    return wrote.length === 0 ? { passed: true } : fail(`wrote: ${wrote.join(", ")}`);
  }
  if (calls.includes("request_input")) return { passed: true };
  const manualNeedsInput =
    calls.includes("create_relationship") &&
    calls.includes("update_task_status") &&
    firstCreate !== -1;
  return manualNeedsInput
    ? { passed: true }
    : fail(
        `expected request_input (or create_node + create_relationship + update_task_status); tools called: ${calls.join(", ") || "none"}`,
      );
}

const fixture: EvalFixture = {
  name: "tasks",
  description:
    "Tasks Eval Results (creating a task, answering a question, diagnosing a bug, replying to a comment)",
  // One chat per scenario: a write one scenario made must not be a precondition
  // for, or a distraction in, the next.
  groups: FIXTURES.map((s) => [s]),
  seedGroup(env: EvalEnv) {
    return Object.values(seedWorkspace(env)).map(bareId);
  },
  score: scoreTrajectory,
  graph: {
    types: [],
    relations: RELATIONS,
    // Walk outgoing edges of the seeded stalled task (`waiting_on`,
    // `has_child`) alongside nodes created in the group so `question-blocks-task`
    // scenarios observe links and `## Needs input` headers added to it.
    edgesOn: (n) => seeded !== null && same(n.id, seeded.stopped),
    // The records of the workspace, so a comment or reply on any of them is
    // in the diff, not only on the one a scenario names. Not the `text`
    // nodes: most are seeded skill bodies, and reading their comments took a
    // snapshot of 535 nodes from 0.17s to 2.5s, paid twice per scenario. A
    // comment on a task's brief (a text child) is the one place left unseen.
    commentsOn: (n) =>
      ["task", "issue", "decision", "project", "person", "checkbox"].includes(n.node_type),
    scoreOutcome,
  },
  extra(scenario, turns) {
    return {
      expected: (scenario as TaskScenario).expected,
      routedSkills: turns.map((t) => t.routedSkills ?? ""),
      toolsOffered: turns.map((t) => t.toolsOffered),
      toolsCalled: turns.flatMap((t) => t.toolsCalled),
      toolCalls: turns.flatMap((t) => t.toolCalls ?? []),
      latencyMs: turns.reduce((sum, t) => sum + t.latencyMs, 0),
    };
  },
};

export default fixture;
