import { describe, expect, test } from "bun:test";
import { isVersionConflict, prNumberOf, readyPullRequests, reportEjected, reportLanded, reportQueued, tasksWaitingOn } from "./merge-task";
import type { Run } from "./record-landed-commit";

const REPO = "NodeSpaceAI/nodespace-core";
const TASK = "3fa8633b-3657-46e1-9b64-9f368fa63892";
const ok = (stdout = "") => ({ ok: true, stdout, stderr: "" });
const bad = (stderr: string) => ({ ok: false, stdout: "", stderr });

const rows = (...items: { id: string; version: number; url: string }[]) =>
  JSON.stringify({ nodes: items.map((i) => ({ id: i.id, version: i.version, properties: { pull_request: { title: "t", url: i.url } } })) });

type Step = ReturnType<typeof ok>;
type StepOrList = Step | Step[];

const batchNode = (opts: { id?: string; version: number; status?: string; url?: string | null }) =>
  JSON.stringify({
    count: 1,
    nodes: [
      {
        id: opts.id ?? TASK,
        version: opts.version,
        properties: {
          ...(opts.status !== undefined ? { status: opts.status } : {}),
          ...(opts.url !== undefined ? { pull_request: opts.url === null ? null : { title: "t", url: opts.url } } : {}),
        },
      },
    ],
    not_found: [],
  });

/** A runner answering as nodespace would; `calls` collects every command run. */
function fake(opts: { query?: Step; batchGet?: StepOrList; setStatus?: StepOrList; create?: Step }): { exec: Run; calls: string[][] } {
  const calls: string[][] = [];
  const next = (value: StepOrList | undefined, fallback: Step): Step => {
    if (value === undefined) return fallback;
    if (!Array.isArray(value)) return value;
    return value.length > 1 ? (value.shift() as Step) : (value[0] ?? fallback);
  };
  const exec: Run = async (command) => {
    calls.push(command);
    if (command[1] === "query") return opts.query ?? ok(rows({ id: TASK, version: 7, url: `https://github.com/${REPO}/pull/12` }));
    if (command[2] === "batch-get") {
      return next(opts.batchGet, ok(batchNode({ version: 8, status: "ready_to_merge", url: `https://github.com/${REPO}/pull/12` })));
    }
    if (command[2] === "set-status") return next(opts.setStatus, ok());
    if (command[1] === "comment") return opts.create ?? ok();
    throw new Error(`unexpected command ${command.join(" ")}`);
  };
  return { exec, calls };
}

describe("prNumberOf", () => {
  test("reads the number a pull request URL ends in", () => expect(prNumberOf("https://github.com/o/r/pull/4426")).toBe(4426));
  test("reads none from another URL", () => expect(prNumberOf("https://github.com/o/r/issues/4426")).toBeNull());
});

describe("readyPullRequests", () => {
  test("lists the PRs of this repo held by ready tasks, asking for the stored status", async () => {
    const { exec, calls } = fake({
      query: ok(
        rows(
          { id: TASK, version: 1, url: `https://github.com/${REPO}/pull/12` },
          { id: "a", version: 1, url: "https://github.com/NodeSpaceAI/nodespace-website/pull/9" },
          { id: "b", version: 1, url: "" }
        )
      ),
    });
    expect(await readyPullRequests(REPO, exec)).toEqual([12]);
    const filters = JSON.parse(calls[0][calls[0].indexOf("--filters") + 1]);
    expect(filters).toEqual([{ type: "property", operator: "equals", property: "status", value: "ready_to_merge", stored: true }]);
  });

  test("returns the reason when the queue cannot be read", async () => {
    expect(await readyPullRequests(REPO, fake({ query: bad("Could not connect to nodespaced") }).exec)).toBe("Could not connect to nodespaced");
  });
});

describe("isVersionConflict", () => {
  test("recognizes both the CLI notice and the daemon's Aborted status", () => {
    expect(
      isVersionConflict(
        `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`
      )
    ).toBe(true);
    expect(isVersionConflict(`Aborted: Version conflict on ${TASK}: expected 7, got 8`)).toBe(true);
    expect(isVersionConflict("version conflict: given 7, current 8")).toBe(true);
  });

  test("does not match a Play rule refusal or connection failure", () => {
    expect(
      isVersionConflict(
        "FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play p1) rejected the write: version conflict text"
      )
    ).toBe(false);
    expect(isVersionConflict("Could not connect to nodespaced")).toBe(false);
  });
});

describe("reportLanded", () => {
  test("moves the task holding the PR to done at the version it read, and writes no note", async () => {
    const { exec, calls } = fake({});
    expect(await reportLanded(12, REPO, exec)).toEqual({ moved: [TASK], failed: [] });
    expect(calls.map((c) => c.slice(0, 3).join(" "))).toEqual(["nodespace query --type", "nodespace node set-status"]);
    expect(calls[1]).toEqual(["nodespace", "node", "set-status", TASK, "done", "--version", "7"]);
    const filters = JSON.parse(calls[0][calls[0].indexOf("--filters") + 1]);
    expect(filters[0]).toMatchObject({ property: "pull_request.url", value: `https://github.com/${REPO}/pull/12` });
  });

  test("touches nothing when no task holds the PR", async () => {
    const { exec, calls } = fake({ query: ok(JSON.stringify({ nodes: [] })) });
    expect(await reportLanded(12, REPO, exec)).toEqual({ moved: [], failed: [] });
    expect(calls).toHaveLength(1);
  });

  test("with no daemon, reports the failure and does not throw", async () => {
    const report = await reportLanded(12, REPO, fake({ query: bad("Could not connect to nodespaced") }).exec);
    expect(report.moved).toEqual([]);
    expect(report.failed[0].reason).toBe("Could not connect to nodespaced");
  });

  test("retries once after a fresh read on a version conflict (CLI notice)", async () => {
    const conflict = `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`;
    const { exec, calls } = fake({ setStatus: [bad(conflict), ok()] });
    const report = await reportLanded(12, REPO, exec);
    expect(report).toEqual({ moved: [TASK], failed: [] });
    expect(calls.slice(1)).toEqual([
      ["nodespace", "node", "set-status", TASK, "done", "--version", "7"],
      ["nodespace", "node", "batch-get", "--id", TASK, "--json"],
      ["nodespace", "node", "set-status", TASK, "done", "--version", "8"],
    ]);
  });

  test("retries once after a fresh read on a raw UpdateNode Aborted version conflict", async () => {
    const conflict = `Error: UpdateNode RPC failed\n\nCaused by:\n    Aborted: Version conflict on ${TASK}: expected 7, got 8`;
    const { exec, calls } = fake({ setStatus: [bad(conflict), ok()] });
    const report = await reportLanded(12, REPO, exec);
    expect(report).toEqual({ moved: [TASK], failed: [] });
    expect(calls.filter((c) => c[2] === "set-status")).toHaveLength(2);
  });

  test("stops after one retry when the version conflict persists and reports the daemon message", async () => {
    const first = `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`;
    const second = `Error: Node ${TASK} has changed since it was read: version 8 was given and it is now at version 9. Nothing was written.`;
    const { exec, calls } = fake({ setStatus: [bad(first), bad(second)] });
    const report = await reportLanded(12, REPO, exec);
    expect(report.moved).toEqual([]);
    expect(report.failed).toEqual([{ id: TASK, reason: second }]);
    expect(calls.filter((c) => c[2] === "set-status")).toHaveLength(2);
    expect(calls.filter((c) => c[2] === "batch-get")).toHaveLength(1);
  });

  test("prints the daemon's Play rule refusal without retrying on a non-conflict failure", async () => {
    const refusal =
      "Error: UpdateNode RPC failed\n\nCaused by:\n" +
      `    FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play 95796b4d) rejected the write to node ${TASK}: unchecked acceptance criterion.`;
    const { exec, calls } = fake({ setStatus: bad(refusal) });
    const report = await reportLanded(12, REPO, exec);
    expect(report.moved).toEqual([]);
    expect(report.failed).toEqual([
      {
        id: TASK,
        reason: `FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play 95796b4d) rejected the write to node ${TASK}: unchecked acceptance criterion.`,
      },
    ]);
    expect(calls.filter((c) => c[2] === "batch-get")).toHaveLength(0);
    expect(calls.filter((c) => c[2] === "set-status")).toHaveLength(1);
  });

  test("prints the daemon's Play rule refusal when the retry after a conflict is refused", async () => {
    const conflict = `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`;
    const refusal =
      "Error: UpdateNode RPC failed\n\nCaused by:\n" +
      `    FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play 95796b4d) rejected the write to node ${TASK}: unchecked item.`;
    const { exec, calls } = fake({ setStatus: [bad(conflict), bad(refusal)] });
    const report = await reportLanded(12, REPO, exec);
    expect(report.moved).toEqual([]);
    expect(report.failed[0].reason).toContain("Play rule 'reject-done-with-an-unchecked-criterion'");
    expect(report.failed[0].reason).not.toContain("UpdateNode RPC failed");
    expect(calls.filter((c) => c[2] === "set-status")).toHaveLength(2);
  });

  test("skips without failing when the fresh read shows the task is already done", async () => {
    const conflict = `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`;
    const { exec, calls } = fake({
      setStatus: [bad(conflict)],
      batchGet: ok(batchNode({ version: 8, status: "done", url: `https://github.com/${REPO}/pull/12` })),
    });
    const report = await reportLanded(12, REPO, exec);
    expect(report).toEqual({ moved: [], failed: [] });
    expect(calls.filter((c) => c[2] === "set-status")).toHaveLength(1);
  });

  test("does not overwrite when the fresh read shows the task moved to another status or PR", async () => {
    const conflict = `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`;
    const cancelled = fake({
      setStatus: [bad(conflict)],
      batchGet: ok(batchNode({ version: 8, status: "cancelled", url: `https://github.com/${REPO}/pull/12` })),
    });
    expect(await reportLanded(12, REPO, cancelled.exec)).toEqual({
      moved: [],
      failed: [{ id: TASK, reason: "status changed to cancelled" }],
    });
    expect(cancelled.calls.filter((c) => c[2] === "set-status")).toHaveLength(1);

    const movedPr = fake({
      setStatus: [bad(conflict)],
      batchGet: ok(batchNode({ version: 8, status: "ready_to_merge", url: `https://github.com/${REPO}/pull/99` })),
    });
    expect(await reportLanded(12, REPO, movedPr.exec)).toEqual({
      moved: [],
      failed: [{ id: TASK, reason: `pull request changed to https://github.com/${REPO}/pull/99` }],
    });
    expect(movedPr.calls.filter((c) => c[2] === "set-status")).toHaveLength(1);

    const unsetPr = fake({
      setStatus: [bad(conflict)],
      batchGet: ok(batchNode({ version: 8, status: "ready_to_merge" })),
    });
    expect(await reportLanded(12, REPO, unsetPr.exec)).toEqual({
      moved: [],
      failed: [{ id: TASK, reason: "pull request was cleared" }],
    });
    expect(unsetPr.calls.filter((c) => c[2] === "set-status")).toHaveLength(1);

    const nullPr = fake({
      setStatus: [bad(conflict)],
      batchGet: ok(batchNode({ version: 8, status: "ready_to_merge", url: null })),
    });
    expect(await reportLanded(12, REPO, nullPr.exec)).toEqual({
      moved: [],
      failed: [{ id: TASK, reason: "pull request was cleared" }],
    });
    expect(nullPr.calls.filter((c) => c[2] === "set-status")).toHaveLength(1);

    const unsetStatus = fake({
      setStatus: [bad(conflict)],
      batchGet: ok(batchNode({ version: 8, url: `https://github.com/${REPO}/pull/12` })),
    });
    expect(await reportLanded(12, REPO, unsetStatus.exec)).toEqual({
      moved: [],
      failed: [{ id: TASK, reason: "status was cleared" }],
    });
    expect(unsetStatus.calls.filter((c) => c[2] === "set-status")).toHaveLength(1);
  });

  test("reports a fresh-read failure or missing node after a version conflict", async () => {
    const conflict = `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`;
    const readFailed = fake({
      setStatus: [bad(conflict)],
      batchGet: bad("Error: GetNodesBatch RPC failed\n\nCaused by:\n    Unavailable: daemon shutting down"),
    });
    expect(await reportLanded(12, REPO, readFailed.exec)).toEqual({
      moved: [],
      failed: [{ id: TASK, reason: "Unavailable: daemon shutting down" }],
    });

    const gone = fake({
      setStatus: [bad(conflict)],
      batchGet: ok(JSON.stringify({ count: 0, nodes: [], not_found: [TASK] })),
    });
    expect(await reportLanded(12, REPO, gone.exec)).toEqual({
      moved: [],
      failed: [{ id: TASK, reason: "node no longer exists" }],
    });
  });
});

describe("tasksWaitingOn", () => {
  test("lists the tasks holding the PR", async () => {
    expect(await tasksWaitingOn(12, REPO, fake({}).exec)).toEqual([TASK]);
  });
  test("is empty when the tasks cannot be read", async () => {
    expect(await tasksWaitingOn(12, REPO, fake({ query: bad("Could not connect to nodespaced") }).exec)).toEqual([]);
  });
});

describe("reportEjected", () => {
  test("moves the task to changes_requested and writes the reason as a comment on it", async () => {
    const { exec, calls } = fake({});
    expect(await reportEjected(12, REPO, "the merge gate failed on it.", exec)).toEqual({ moved: [TASK], failed: [] });
    expect(calls[1]).toEqual(["nodespace", "node", "set-status", TASK, "changes_requested", "--version", "7"]);
    expect(calls[2].slice(0, 5)).toEqual(["nodespace", "comment", "add", TASK, "--content"]);
    expect(calls[2][5]).toContain("the merge gate failed on it.");
  });

  test("says so when the task moved but the reason was not written", async () => {
    const report = await reportEjected(12, REPO, "why", fake({ create: bad("daemon went away") }).exec);
    expect(report.moved).toEqual([TASK]);
    expect(report.failed[0].reason).toContain("daemon went away");
  });

  test("writes no reason for a task that could not be moved", async () => {
    const { exec, calls } = fake({ setStatus: bad("rejected") });
    await reportEjected(12, REPO, "why", exec);
    expect(calls.some((c) => c[1] === "comment")).toBe(false);
  });
});

describe("reportQueued", () => {
  const url = `https://github.com/${REPO}/pull/12`;
  const conflict = `Error: Node ${TASK} has changed since it was read: version 7 was given and it is now at version 8. Nothing was written.`;
  const statusesAsked = (calls: string[][]): unknown => {
    const filters = JSON.parse(calls[0][calls[0].indexOf("--filters") + 1]) as { property: string; value: unknown }[];
    return filters.find((f) => f.property === "status")?.value;
  };

  test("moves a task holding the PR from in_review or changes_requested to ready_to_merge at the version it read", async () => {
    const { exec, calls } = fake({});
    expect(await reportQueued(12, REPO, exec)).toEqual({ moved: [TASK], failed: [] });
    expect(statusesAsked(calls)).toEqual(["in_review", "changes_requested"]);
    expect(calls[1]).toEqual(["nodespace", "node", "set-status", TASK, "ready_to_merge", "--version", "7"]);
  });

  test("reads only reviewed tasks, so a task in any other status is never written", async () => {
    const { exec, calls } = fake({ query: ok(JSON.stringify({ nodes: [] })) });
    expect(await reportQueued(12, REPO, exec)).toEqual({ moved: [], failed: [] });
    expect(calls).toHaveLength(1);
    expect(statusesAsked(calls)).not.toContain("in_progress");
    expect(statusesAsked(calls)).not.toContain("done");
  });

  test("retries once on a version conflict, accepting a fresh read still at changes_requested", async () => {
    const { exec, calls } = fake({ setStatus: [bad(conflict), ok()], batchGet: ok(batchNode({ version: 8, status: "changes_requested", url })) });
    expect(await reportQueued(12, REPO, exec)).toEqual({ moved: [TASK], failed: [] });
    expect(calls[3]).toEqual(["nodespace", "node", "set-status", TASK, "ready_to_merge", "--version", "8"]);
  });

  test("does not write over a task that moved to another status meanwhile", async () => {
    const { exec } = fake({ setStatus: bad(conflict), batchGet: ok(batchNode({ version: 8, status: "done", url })) });
    expect((await reportQueued(12, REPO, exec)).failed).toEqual([{ id: TASK, reason: "status changed to done" }]);
  });

  test("reports a failed write and does not throw", async () => {
    expect(await reportQueued(12, REPO, fake({ setStatus: bad("rejected") }).exec)).toEqual({ moved: [], failed: [{ id: TASK, reason: "rejected" }] });
  });

  test("with no daemon, reports it and does not throw", async () => {
    const report = await reportQueued(12, REPO, fake({ query: bad("Could not connect to nodespaced") }).exec);
    expect(report.failed[0].reason).toBe("Could not connect to nodespaced");
  });
});
