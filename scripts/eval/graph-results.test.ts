/**
 * Unit tests for eval results as graph records: which baseline a suite reads,
 * the file the runner compares with, what a recorded run holds and links, and
 * how a branch finds its issue. A fake `nodespace` stands in for the workspace.
 */

import { describe, expect, test } from "bun:test";
import { toBaseline } from "./baseline.ts";
import {
  baselineFile,
  currentBaseline,
  issueIdForPrefix,
  issueIdPrefixOf,
  recordRun,
  runProperties,
  type Cli,
  type CliResult,
  type RunRecord,
  currentPullRequest,
} from "./graph-results.ts";
import { aggregateReps, readBaselineReliability } from "./runner.ts";
import type { EvalResults, Provenance, RepResult, ScenarioResult } from "./types.ts";

const SHA = "0123456789abcdef0123456789abcdef01234567";
const COMMIT = { title: "0123456 Eval", url: `https://github.com/o/r/commit/${SHA}` };

const provenance = (): Provenance => ({
  model: "gemma-4-e4b-q4km",
  recordedAt: "2026-12-12T20:00:00.000Z",
  hostMemoryGb: 17.2,
  nCtx: 32768,
  evalCommit: SHA,
  dirty: false,
  guidance: { skill: [] },
});

const scenario = (id: string, passed: boolean): ScenarioResult => ({
  id,
  scenario: id,
  prompt: "p",
  passed,
  ...(passed ? {} : { failure: "wrong skill" }),
  turns: [],
});

const rep = (n: number): RepResult => ({
  rep: n,
  provenance: provenance(),
  durationMs: 1000,
  summary: { total: 2, passed: 1, failed: 1 } as RepResult["summary"],
  results: [scenario("a", true), scenario("b", false)],
});

const results = (): EvalResults => {
  const reps = [rep(1), rep(2), rep(3)];
  return { eval: "routing", label: "main", provenance: provenance(), aggregate: aggregateReps(reps.map((r) => r.results)), reps };
};

const ok = (stdout: string): CliResult => ({ ok: true, stdout, stderr: "" });
const nodes = (...n: object[]) => ok(JSON.stringify({ nodes: n }));

describe("currentBaseline", () => {
  test("asks for the newest baseline of the suite", () => {
    let args: string[] = [];
    const cli: Cli = (a) => ((args = a), nodes({ id: "n1", properties: { runs: 3 } }));
    expect(currentBaseline(cli, "routing")).toEqual({ id: "n1", properties: { runs: 3 } });
    const filters = JSON.parse(args[args.indexOf("--filters") + 1]);
    expect(filters).toContainEqual({ type: "property", operator: "equals", property: "suite", value: "routing" });
    expect(filters).toContainEqual({ type: "property", operator: "equals", property: "kind", value: "baseline" });
    expect(args[args.indexOf("--limit") + 1]).toBe("1");
  });

  test("is null for a suite with no baseline", () => {
    expect(currentBaseline(() => nodes(), "tasks")).toBeNull();
  });

  test("throws when the workspace cannot be read, so a run is never silently unmeasured", () => {
    const cli: Cli = () => ({ ok: false, stdout: "", stderr: "Error: unknown type eval-run" });
    expect(() => currentBaseline(cli, "routing")).toThrow("unknown type eval-run");
  });
});

describe("the baseline file a run compares with", () => {
  test("reads back as the verdicts of the run that was recorded", () => {
    const props = runProperties("routing", "baseline", toBaseline(results()), COMMIT, null);
    const file = baselineFile({ id: "n1", properties: props });
    const base = readBaselineReliability(JSON.parse(JSON.stringify(file)));
    expect(base?.reps).toBe(3);
    expect(base?.byId.get("a")?.passedAll).toBe(true);
    expect(base?.byId.get("b")?.passedAll).toBe(false);
  });

  test("is null when the node holds no scenarios", () => {
    expect(baselineFile({ id: "n1", properties: {} })).toBeNull();
  });
});

describe("runProperties", () => {
  test("names the suite, model, context, runs, timing, known failures and the full commit", () => {
    const p = runProperties("routing", "baseline", toBaseline(results()), COMMIT, null);
    expect(p).toMatchObject({ suite: "routing", kind: "baseline", model: "gemma-4-e4b-q4km", context_size: 32768, runs: 3, runtime_ms: 3000, commit: COMMIT });
    expect(JSON.parse(p.known_failures as string)).toEqual([{ id: "b", passedReps: 0, scoredReps: 3, failure: "wrong skill" }]);
    expect(p).not.toHaveProperty("pull_request");
  });

  test("a pull request result carries its pull request", () => {
    const pr = { title: "t", url: "https://github.com/o/r/pull/1" };
    expect(runProperties("routing", "pull_request_result", toBaseline(results()), COMMIT, pr).pull_request).toEqual(pr);
  });
});

describe("recordRun", () => {
  const record = (over: Partial<RunRecord>): { calls: string[][]; id: string } => {
    const calls: string[][] = [];
    const cli: Cli = (a) => (calls.push(a), a.includes("node") ? ok('{"id":"new"}') : ok(""));
    const id = recordRun(cli, {
      suite: "routing", kind: "baseline", results: results(), commit: COMMIT, pullRequest: null,
      issueId: null, comparedAgainst: null, supersedes: null, knownFailureIssues: [], ...over,
    });
    return { calls, id };
  };
  const links = (calls: string[][]) => calls.filter((c) => c[0] === "relationship").map((c) => `${c[c.indexOf("--type") + 1]}:${c[c.indexOf("--to") + 1]}`);

  test("a new baseline supersedes the previous one", () => {
    const { id, calls } = record({ supersedes: "old" });
    expect(id).toBe("new");
    expect(links(calls)).toEqual(["supersedes:old"]);
  });

  test("a pull request result links its issue and the baseline it was compared with", () => {
    const { calls } = record({ kind: "pull_request_result", issueId: "iss", comparedAgainst: "base" });
    expect(links(calls)).toEqual(["measures:iss", "compared_against:base"]);
  });

  test("links the issues tracking known failures", () => {
    expect(links(record({ knownFailureIssues: ["i1", "i2"] }).calls)).toEqual(["known_failure_issues:i1", "known_failure_issues:i2"]);
  });

  test("a link that fails names the written run", () => {
    const cli: Cli = (a) => (a.includes("node") ? ok('{"id":"new"}') : { ok: false, stdout: "", stderr: "Error: nope" });
    expect(() =>
      recordRun(cli, { suite: "routing", kind: "baseline", results: results(), commit: COMMIT, pullRequest: null, issueId: null, comparedAgainst: null, supersedes: "old", knownFailureIssues: [] }),
    ).toThrow("eval run new was written but its supersedes link to old was not");
  });
});

describe("a branch's issue", () => {
  test("is named by the first eight hex digits after issue-", () => {
    expect(issueIdPrefixOf("worktree-issue-8c4a85f8-every-eval-suite-has")).toBe("8c4a85f8");
    expect(issueIdPrefixOf("issue-8c4a85f8")).toBe("8c4a85f8");
    expect(issueIdPrefixOf("main")).toBeNull();
    expect(issueIdPrefixOf("issue-4c885c8c-eval-one-command")).toBe("4c885c8c");
    expect(issueIdPrefixOf("issue-eval-baselines")).toBeNull();
  });

  test("resolves to the one issue whose id starts with it", () => {
    expect(issueIdForPrefix(() => nodes({ id: "8c4a85f8-aaaa" }), "8c4a85f8")).toBe("8c4a85f8-aaaa");
    expect(issueIdForPrefix(() => nodes({ id: "8c4a85f8-a" }, { id: "8c4a85f8-b" }), "8c4a85f8")).toBeNull();
    expect(issueIdForPrefix(() => nodes(), "8c4a85f8")).toBeNull();
  });
});

describe("currentPullRequest", () => {
  const pr = JSON.stringify({ title: "T", url: "https://github.com/o/r/pull/1" });

  test("looks an issue worktree's branch up by its remote name, without the worktree- prefix", () => {
    let asked: string[] = [];
    const link = currentPullRequest("worktree-issue-96d0fd88-x", (args) => ((asked = args), { status: 0, stdout: pr }));
    expect(asked[2]).toBe("issue-96d0fd88-x");
    expect(link).toEqual({ title: "T", url: "https://github.com/o/r/pull/1" });
  });

  test("a branch with no pull request links none", () => {
    expect(currentPullRequest("worktree-issue-96d0fd88-x", () => ({ status: 1, stdout: "" }))).toBeNull();
    expect(currentPullRequest(null, () => ({ status: 0, stdout: pr }))).toBeNull();
  });
});
