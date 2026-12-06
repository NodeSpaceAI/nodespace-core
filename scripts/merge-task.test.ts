import { describe, expect, test } from "bun:test";
import { prNumberOf, readyPullRequests, reportEjected, reportLanded, tasksWaitingOn } from "./merge-task";
import type { Run } from "./record-landed-commit";

const REPO = "NodeSpaceAI/nodespace-core";
const TASK = "3fa8633b-3657-46e1-9b64-9f368fa63892";
const ok = (stdout = "") => ({ ok: true, stdout, stderr: "" });
const bad = (stderr: string) => ({ ok: false, stdout: "", stderr });

const rows = (...items: { id: string; version: number; url: string }[]) =>
  JSON.stringify({ nodes: items.map((i) => ({ id: i.id, version: i.version, properties: { pull_request: { title: "t", url: i.url } } })) });

/** A runner answering as nodespace would; `calls` collects every command run. */
function fake(opts: { query?: ReturnType<typeof ok>; setStatus?: ReturnType<typeof ok>; create?: ReturnType<typeof ok> }): { exec: Run; calls: string[][] } {
  const calls: string[][] = [];
  const exec: Run = async (command) => {
    calls.push(command);
    if (command[1] === "query") return opts.query ?? ok(rows({ id: TASK, version: 7, url: `https://github.com/${REPO}/pull/12` }));
    if (command[2] === "set-status") return opts.setStatus ?? ok();
    if (command[2] === "create") return opts.create ?? ok();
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

  test("a version conflict is reported, not retried", async () => {
    const { exec, calls } = fake({ setStatus: bad("version conflict: given 7, current 8") });
    const report = await reportLanded(12, REPO, exec);
    expect(report.failed).toEqual([{ id: TASK, reason: "version conflict: given 7, current 8" }]);
    expect(calls.filter((c) => c[2] === "set-status")).toHaveLength(1);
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
  test("moves the task to changes_requested and writes the reason under it", async () => {
    const { exec, calls } = fake({});
    expect(await reportEjected(12, REPO, "the merge gate failed on it.", exec)).toEqual({ moved: [TASK], failed: [] });
    expect(calls[1]).toEqual(["nodespace", "node", "set-status", TASK, "changes_requested", "--version", "7"]);
    expect(calls[2].slice(0, 7)).toEqual(["nodespace", "node", "create", "--type", "text", "--parent", TASK]);
    expect(calls[2][8]).toContain("the merge gate failed on it.");
  });

  test("says so when the task moved but the reason was not written", async () => {
    const report = await reportEjected(12, REPO, "why", fake({ create: bad("daemon went away") }).exec);
    expect(report.moved).toEqual([TASK]);
    expect(report.failed[0].reason).toContain("daemon went away");
  });

  test("writes no reason for a task that could not be moved", async () => {
    const { exec, calls } = fake({ setStatus: bad("rejected") });
    await reportEjected(12, REPO, "why", exec);
    expect(calls.some((c) => c[2] === "create")).toBe(false);
  });
});
