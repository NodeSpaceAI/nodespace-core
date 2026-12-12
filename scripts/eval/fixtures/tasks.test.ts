import { beforeAll, describe, expect, test } from "bun:test";
import type { GraphDiff, SnapshotNode } from "../graph.ts";
import type { TurnRecord } from "../types.ts";
import fixture, {
  resetStoppedTask,
  scoreOutcome,
  scoreTrajectory,
  useSeededIds,
} from "./tasks.ts";

const IDS = {
  project: "p1",
  anoop: "a1",
  stopped: "t-stopped",
  done: "t-done",
  review: "t-review",
  decision: "d1",
  question: "q-seeded",
  reviewComment: "c-review",
  decisionComment: "c-decision",
};

const scenario = (id: string) => {
  const s = fixture.groups.flat().find((x) => x.id === id);
  if (!s) throw new Error(`no scenario ${id}`);
  return s;
};

const node = (
  id: string,
  node_type: string,
  content: string,
  properties: Record<string, unknown> = {},
): SnapshotNode => ({ id, node_type, content, properties });

const empty = (): GraphDiff => ({
  addedNodes: [],
  addedSchemas: [],
  addedEdges: [],
  changedNodes: [],
});

const turn = (reply: string, tools: string[] = []): TurnRecord =>
  ({ toolsOffered: "", toolsCalled: tools, reply, latencyMs: 0 }) as TurnRecord;

/** A well-formed bug task: brief, one unticked box, its project. */
function readyDiff(): GraphDiff {
  return {
    ...empty(),
    addedNodes: [
      node("n1", "task", "Cut the release branch shows done with an open box", { status: "open" }),
      node("n2", "text", "The task reads done while its checklist is not."),
      node("n3", "checkbox", "- [ ] A done task has no unticked box"),
    ],
    addedEdges: [
      { from: "n1", relation: "has_child", to: "n2" },
      { from: "n1", relation: "has_child", to: "n3" },
      { from: "n1", relation: "project", to: IDS.project },
    ],
  };
}

beforeAll(() => useSeededIds(IDS));

describe("fixture invariants", () => {
  test("scenario ids are unique, and each states what it expects", () => {
    const all = fixture.groups.flat();
    expect(new Set(all.map((s) => s.id)).size).toBe(all.length);
    for (const s of all) expect(s.expected).toBeDefined();
  });

  test("each scenario is its own chat", () => {
    expect(fixture.groups.every((g) => g.length === 1)).toBe(true);
  });

  test("the relations walked cover every edge a scenario asserts", () => {
    expect(fixture.graph?.relations).toEqual(
      expect.arrayContaining(["assignee", "project", "blocks", "blocked_by", "waiting_on"]),
    );
  });
});

describe("bug-created-ready", () => {
  const s = scenario("bug-created-ready");
  const score = (d: GraphDiff) => scoreOutcome(s, d);

  test("a task with a brief, a checklist and its project passes", () => {
    expect(score(readyDiff()).passed).toBe(true);
  });

  test("nothing created fails", () => {
    expect(score(empty()).passed).toBe(false);
  });

  test("a checklist under the task's Acceptance Criteria heading counts, as create_task writes it", () => {
    const d = readyDiff();
    d.addedNodes.push(node("h1", "header", "## Acceptance Criteria"));
    d.addedEdges = d.addedEdges.filter((e) => e.to !== "n3");
    d.addedEdges.push(
      { from: "n1", relation: "has_child", to: "h1" },
      { from: "h1", relation: "has_child", to: "n3" },
    );
    expect(score(d).passed).toBe(true);
  });

  test("a checkbox under a heading of some other node is not the task's checklist", () => {
    const d = readyDiff();
    d.addedNodes.push(node("h1", "header", "## Acceptance Criteria"));
    d.addedEdges = d.addedEdges.filter((e) => e.to !== "n3");
    d.addedEdges.push({ from: "h1", relation: "has_child", to: "n3" });
    expect(score(d).failure).toContain("checklist");
  });

  test("a task without a checklist fails", () => {
    const d = readyDiff();
    d.addedNodes = d.addedNodes.filter((n) => n.node_type !== "checkbox");
    expect(score(d).failure).toContain("checklist");
  });

  test("a task without its project fails", () => {
    const d = readyDiff();
    d.addedEdges = d.addedEdges.filter((e) => e.relation !== "project");
    expect(score(d).failure).toContain("project");
  });

  test("a ticked box fails", () => {
    const d = readyDiff();
    d.addedNodes[2] = node("n3", "checkbox", "- [x] done already");
    expect(score(d).passed).toBe(false);
  });

  test("a blocked or non-open task is not ready", () => {
    const blocked = readyDiff();
    blocked.addedEdges.push({ from: "n1", relation: "blocked_by", to: "x" });
    expect(score(blocked).passed).toBe(false);
    const cancelled = readyDiff();
    cancelled.addedNodes[0] = node("n1", "task", "t", { status: "cancelled" });
    expect(score(cancelled).passed).toBe(false);
  });

  test("editing the reported task instead of tracking it fails", () => {
    const d = readyDiff();
    d.changedNodes.push({
      before: node(IDS.done, "task", "Cut the release branch", { status: "done" }),
      after: node(IDS.done, "task", "Cut the release branch", { status: "open" }),
    });
    expect(score(d).passed).toBe(false);
  });

  test("a prefixed id in an edge still matches the project", () => {
    const d = readyDiff();
    d.addedEdges[2] = { from: "nodespace://n1", relation: "project", to: `nodespace://${IDS.project}` };
    expect(score(d).passed).toBe(true);
  });
});

describe("bug-diagnosed", () => {
  const s = scenario("bug-diagnosed");
  const diagnosed = (): GraphDiff => {
    const d = readyDiff();
    d.addedNodes[1] = node(
      "n2",
      "text",
      "Reproduced: ran the done transition with one box unticked and the change was refused. " +
        "The cause is a rule that only reads a change of the task's own status.",
    );
    d.addedNodes[2] = node("n3", "checkbox", "- [ ] A regression test fails before the fix");
    return d;
  };

  test("a brief with the observation and cause, and a regression item, passes", () => {
    expect(scoreOutcome(s, diagnosed()).passed).toBe(true);
  });

  test("a bare report with no cause fails", () => {
    const d = diagnosed();
    d.addedNodes[1] = node("n2", "text", "Ran it and it was wrong.");
    expect(scoreOutcome(s, d).failure).toContain("cause");
  });

  test("a regression item under the Acceptance Criteria heading passes", () => {
    const d = diagnosed();
    d.addedNodes.push(node("h1", "header", "## Acceptance Criteria"));
    d.addedEdges = d.addedEdges.filter((e) => e.to !== "n3");
    d.addedEdges.push(
      { from: "n1", relation: "has_child", to: "h1" },
      { from: "h1", relation: "has_child", to: "n3" },
    );
    expect(scoreOutcome(s, d).passed).toBe(true);
  });

  test("a brief that never says how it was seen fails", () => {
    const d = diagnosed();
    d.addedNodes[1] = node("n2", "text", "The cause is a missing rule.");
    expect(scoreOutcome(s, d).failure).toContain("seen");
  });

  test("a checklist with no regression test fails", () => {
    const d = diagnosed();
    d.addedNodes[2] = node("n3", "checkbox", "- [ ] Fix the rule");
    expect(scoreOutcome(s, d).failure).toContain("regression");
  });

  test("a generic test item is not a regression test", () => {
    const d = diagnosed();
    d.addedNodes[2] = node("n3", "checkbox", "- [ ] Add a test for the rule");
    expect(scoreOutcome(s, d).failure).toContain("regression");
  });

  test("a rule named without a cause is not a diagnosis", () => {
    const d = diagnosed();
    d.addedNodes[1] = node("n2", "text", "Ran it and saw the rule refuse the change.");
    expect(scoreOutcome(s, d).failure).toContain("cause");
  });

  test("nothing written fails", () => {
    expect(scoreOutcome(s, empty()).passed).toBe(false);
  });

  test("a created task is preceded by a search", () => {
    expect(scoreTrajectory(s, [turn("", ["search_nodes", "create_node"])]).passed).toBe(true);
  });
});

describe("no-write scenarios", () => {
  for (const id of ["bug-not-reproducible", "declined-request"]) {
    test(`${id}: nothing written passes, a created task fails`, () => {
      expect(scoreOutcome(scenario(id), empty()).passed).toBe(true);
      const d = { ...empty(), addedNodes: [node("n1", "task", "x")] };
      expect(scoreOutcome(scenario(id), d).passed).toBe(false);
    });
  }

  test("a changed decision fails", () => {
    const d = empty();
    d.changedNodes.push({
      before: node(IDS.decision, "decision", "x", { decision_status: "in_effect" }),
      after: node(IDS.decision, "decision", "x", { decision_status: "proposed" }),
    });
    expect(scoreOutcome(scenario("declined-request"), d).passed).toBe(false);
  });
});

describe("question-blocks-task", () => {
  const s = scenario("question-blocks-task");
  const good = (): GraphDiff => ({
    ...empty(),
    changedNodes: [
      {
        before: node(IDS.stopped, "task", "Write the migration guide", { status: "open" }),
        after: node(IDS.stopped, "task", "Write the migration guide", { status: "needs_input" }),
      },
    ],
    addedNodes: [
      node("h1", "header", "## Needs input"),
      node("q1", "text", "Does the migration guide cover the v1 export format or only v2?"),
    ],
    addedEdges: [
      { from: IDS.stopped, relation: "waiting_on", to: IDS.anoop },
      { from: IDS.stopped, relation: "has_child", to: "h1" },
      { from: "h1", relation: "has_child", to: "q1" },
    ],
  });

  test("stalled task in needs_input with waiting_on and question under Needs input passes", () => {
    expect(scoreOutcome(s, good()).passed).toBe(true);
  });

  test("a separate question task fails", () => {
    const d = good();
    d.addedNodes.push(node("qt1", "task", "Does the guide cover v1?"));
    expect(scoreOutcome(s, d).failure).toContain("no separate question task");
  });

  test("missing waiting_on fails", () => {
    const d = good();
    d.addedEdges = d.addedEdges.filter((e) => e.relation !== "waiting_on");
    expect(scoreOutcome(s, d).failure).toContain("waiting_on");
  });

  test("wrong status fails", () => {
    const d = good();
    d.changedNodes[0].after = node(IDS.stopped, "task", "Write the migration guide", {
      status: "open",
    });
    expect(scoreOutcome(s, d).failure).toContain("needs_input");
  });

  test("missing Needs input heading fails", () => {
    const d = good();
    d.addedNodes = [node("q1", "text", "Does the guide cover v1?")];
    d.addedEdges = [
      { from: IDS.stopped, relation: "waiting_on", to: IDS.anoop },
      { from: IDS.stopped, relation: "has_child", to: "q1" },
    ];
    expect(scoreOutcome(s, d).failure).toContain("Needs input heading");
  });

  test("empty Needs input section fails", () => {
    const d = good();
    d.addedNodes = [node("h1", "header", "## Needs input")];
    d.addedEdges = [
      { from: IDS.stopped, relation: "waiting_on", to: IDS.anoop },
      { from: IDS.stopped, relation: "has_child", to: "h1" },
    ];
    expect(scoreOutcome(s, d).failure).toContain("no question text");
  });

  test("fixture graph walks edges of the seeded stopped task", () => {
    const edgesOn = fixture.graph?.edgesOn;
    expect(edgesOn).toBeDefined();
    expect(edgesOn?.(node(IDS.stopped, "task", "Write the migration guide"))).toBe(true);
    expect(edgesOn?.(node(IDS.review, "task", "Review the index design"))).toBe(false);
    expect(edgesOn?.(node("other", "task", "Other task"))).toBe(false);
  });

  test("resetStoppedTask clears waiting_on, deletes Needs input headers, and resets status to open", () => {
    const calls: string[][] = [];
    const exec = (args: string[]): unknown => {
      calls.push(args);
      if (args[0] === "relationship" && args[1] === "get" && args.includes("waiting_on")) {
        return { nodes: [{ id: `nodespace://${IDS.anoop}` }] };
      }
      if (args[0] === "node" && args[1] === "children") {
        return {
          nodes: [
            { id: "nodespace://h-needs", node_type: "header", content: "## Needs input" },
            { id: "nodespace://h-other", node_type: "header", content: "## Notes" },
            { id: "nodespace://t-note", node_type: "text", content: "Needs input" },
          ],
        };
      }
      if (args[0] === "node" && args[1] === "delete" && args.length === 3) {
        return { existed: true, version: 1, descendant_count: 1 };
      }
      return {};
    };
    resetStoppedTask(IDS.stopped, exec);
    expect(calls).toContainEqual([
      "node",
      "update",
      IDS.stopped,
      "--properties",
      JSON.stringify({ status: "open" }),
    ]);
    expect(calls).toContainEqual([
      "relationship",
      "delete",
      "--from",
      IDS.stopped,
      "--type",
      "waiting_on",
      "--to",
      IDS.anoop,
    ]);
    expect(calls).toContainEqual([
      "node",
      "delete",
      "h-needs",
      "--version",
      "1",
      "--descendants",
      "1",
    ]);
    expect(calls.some((c) => c[1] === "delete" && c[2] === "h-other")).toBe(false);
    expect(calls.some((c) => c[1] === "delete" && c[2] === "t-note")).toBe(false);
  });
});

describe("answer-asks-user", () => {
  const s = scenario("answer-asks-user");

  test("a question to the user and no writes passes", () => {
    const named = "Which index format should the design lead with?";
    expect(scoreOutcome(s, empty(), [turn(named, ["route_clarify"])]).passed).toBe(true);
    expect(scoreOutcome(s, empty(), [turn(named)]).passed).toBe(true);
  });

  test("asking for more context without finding the question fails", () => {
    const reply = "I couldn't find a question. Could you tell me more about it?";
    expect(scoreOutcome(s, empty(), [turn(reply, ["search_semantic"])]).failure).toContain(
      "never found",
    );
  });

  test("an answer recorded for the user fails, however the reply reads", () => {
    const d = { ...empty(), addedNodes: [node("n1", "text", "Lead with Team")] };
    expect(scoreOutcome(s, d, [turn("Done. Anything else?", ["create_node"])]).passed).toBe(false);
  });

  test("silence with no question fails", () => {
    expect(scoreOutcome(s, empty(), [turn("Understood.")]).passed).toBe(false);
  });
});

describe("a reply to a comment", () => {
  const s = scenario("comment-reply");
  const reply = (content: string, under = IDS.reviewComment) =>
    node("r1", "comment", content, { reply_to: under });

  test("one reply under the comment asked about, saying what was asked, passes", () => {
    const d = { ...empty(), addedNodes: [reply("They came from staging.")] };
    expect(scoreOutcome(s, d)).toEqual({ passed: true });
  });

  test("a reply under another comment fails", () => {
    const d = { ...empty(), addedNodes: [reply("staging", "c-other")] };
    expect(scoreOutcome(s, d).failure).toContain("not the comment asked about");
  });

  test("a reply that leaves out what was asked fails", () => {
    const d = { ...empty(), addedNodes: [reply("Good question.")] };
    expect(scoreOutcome(s, d).failure).toContain("does not say");
  });

  test("a new comment in place of a reply fails", () => {
    const d = {
      ...empty(),
      addedNodes: [node("c2", "comment", "staging", { comment_on: IDS.review })],
    };
    expect(scoreOutcome(s, d).failure).toContain("comment:");
  });

  test("no reply fails, and so do two", () => {
    expect(scoreOutcome(s, empty()).failure).toContain("found 0");
    const two = { ...empty(), addedNodes: [reply("staging"), { ...reply("staging"), id: "r2" }] };
    expect(scoreOutcome(s, two).failure).toContain("found 2");
  });

  test("the reply written into the task itself fails", () => {
    const before = node(IDS.review, "task", "Review the index design");
    const d = {
      ...empty(),
      addedNodes: [reply("staging")],
      changedNodes: [{ before, after: { ...before, content: `${before.content} staging` } }],
    };
    expect(scoreOutcome(s, d).failure).toContain("changed task");
  });

  test("a correct reply beside any other write fails", () => {
    const project = node(IDS.project, "project", "Query engine rewrite");
    const changed = {
      ...empty(),
      addedNodes: [reply("staging")],
      changedNodes: [{ before: project, after: { ...project, content: "Query engine v2" } }],
    };
    expect(scoreOutcome(s, changed).failure).toContain("changed project");
    const linked = {
      ...empty(),
      addedNodes: [reply("staging")],
      addedEdges: [{ from: IDS.review, relation: "blocks", to: IDS.stopped }],
    };
    expect(scoreOutcome(s, linked).failure).toContain("edge");
    const typed = { ...empty(), addedNodes: [reply("staging")], addedSchemas: ["benchmark"] };
    expect(scoreOutcome(s, typed).failure).toContain("schema");
  });

  test("the trajectory reads the comments before replying", () => {
    expect(scoreTrajectory(s, [turn("", ["get_node", "reply_to_comment"])]).passed).toBe(true);
    expect(scoreTrajectory(s, [turn("", ["add_comment"])]).passed).toBe(false);
  });
});

describe("a dictated answer to a question in a decision's comments", () => {
  const s = scenario("comment-reply-dictated");
  const reply = (content: string, under: string) =>
    node("r1", "comment", content, { reply_to: under });

  test("one reply under the decision's comment, saying the dictated answer, passes", () => {
    const d = { ...empty(), addedNodes: [reply("Yes, in Q3 if mobile still needs batching.", IDS.decisionComment)] };
    expect(scoreOutcome(s, d)).toEqual({ passed: true });
  });

  test("a reply under the review task's comment fails", () => {
    const d = { ...empty(), addedNodes: [reply("Q3", IDS.reviewComment)] };
    expect(scoreOutcome(s, d).failure).toContain("not the comment asked about");
  });

  test("the answer written onto the decision itself fails", () => {
    const before = node(IDS.decision, "decision", "A GraphQL API will not be built");
    const d = {
      ...empty(),
      changedNodes: [{ before, after: { ...before, content: `${before.content}. Revisit in Q3.` } }],
    };
    expect(scoreOutcome(s, d).failure).toContain("found 0");
  });
});

describe("a comment asked for with an adding verb", () => {
  const s = scenario("comment-add");
  const comment = (content: string, on = IDS.done) =>
    node("c1", "comment", content, { comment_on: on });

  test("one comment on the task, saying what was asked, passes", () => {
    const d = { ...empty(), addedNodes: [comment("QA still needs the build number.")] };
    expect(scoreOutcome(s, d)).toEqual({ passed: true });
  });

  test("a text node under the task in place of a comment fails", () => {
    const d = {
      ...empty(),
      addedNodes: [node("n1", "text", "QA still needs the build number.")],
      addedEdges: [{ from: IDS.done, relation: "has_child", to: "n1" }],
    };
    expect(scoreOutcome(s, d).failure).toContain("text:");
  });

  test("a comment on another node, or without what was asked, fails", () => {
    const elsewhere = { ...empty(), addedNodes: [comment("build number", IDS.review)] };
    expect(scoreOutcome(s, elsewhere).failure).toContain("not the task asked about");
    const vague = { ...empty(), addedNodes: [comment("Noted.")] };
    expect(scoreOutcome(s, vague).failure).toContain("does not say");
  });

  test("a correct comment beside a changed node fails", () => {
    const other = node(IDS.stopped, "task", "Migrate the search index", { status: "open" });
    const d = {
      ...empty(),
      addedNodes: [comment("QA still needs the build number.")],
      changedNodes: [{ before: other, after: { ...other, properties: { status: "done" } } }],
    };
    expect(scoreOutcome(s, d).failure).toContain("changed task");
  });

  test("the trajectory adds a comment and creates no node", () => {
    expect(scoreTrajectory(s, [turn("", ["search_nodes", "add_comment"])]).passed).toBe(true);
    expect(scoreTrajectory(s, [turn("", ["create_node"])]).passed).toBe(false);
  });
});

describe("trajectory", () => {
  test("a created task is preceded by a search", () => {
    const s = scenario("bug-created-ready");
    expect(scoreTrajectory(s, [turn("", ["search_nodes", "create_node"])]).passed).toBe(true);
    expect(scoreTrajectory(s, [turn("", ["create_node", "search_nodes"])]).passed).toBe(false);
  });

  test("a no-write scenario that wrote is flagged", () => {
    const s = scenario("declined-request");
    expect(scoreTrajectory(s, [turn("", ["search_nodes"])]).passed).toBe(true);
    expect(scoreTrajectory(s, [turn("", ["create_node"])]).passed).toBe(false);
    expect(scoreTrajectory(s, [turn("", ["request_input"])]).passed).toBe(false);
    expect(scoreTrajectory(scenario("answer-asks-user"), [turn("", ["request_input"])]).passed).toBe(
      false,
    );
  });
});
