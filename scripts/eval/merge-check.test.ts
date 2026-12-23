// The merge check for eval results, through fixture eval-run nodes: each refusal and each pass.
import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import type { Cli } from "./graph-results.ts";
import { acceptedRegressions, checkEvalResults, commitShaOf, gitIn, promoteResults, regressions, type Git, type RunNode } from "./merge-check.ts";

const PR = "https://github.com/o/r/pull/9";
const SHA = "a".repeat(40);
const HEAD = "b".repeat(40);
const ok = (stdout = "") => ({ ok: true, stdout, stderr: "" });

const scenario = (id: string, over: Record<string, unknown> = {}) => ({ id, scoredReps: 3, passedReps: 3, passedAll: true, ...over });
const run = (id: string, scenarios: unknown[], extra: Record<string, unknown> = {}): RunNode => ({
  id,
  properties: { scenarios: JSON.stringify(scenarios), commit: { title: "t", url: `https://github.com/o/r/commit/${SHA}` }, ...extra },
});

interface World {
  /** The newest baseline of the suite (a query for kind=baseline). */
  baseline?: RunNode | null;
  /** The newest baseline of a suite that has its own: a suite not named here uses `baseline`. */
  baselines?: Record<string, RunNode | null>;
  /** The newest result linking the PR (a query for kind=pull_request_result). */
  result?: RunNode | null;
  comparedAgainst?: string | null;
  byId?: Record<string, RunNode>;
  queryFails?: boolean;
  /** The pull request is held by an issue. */
  heldIssue?: boolean;
  /** The newest result that links no pull request but measures the held issue. */
  measuringResult?: RunNode | null;
}

function cliFor(world: World): { cli: Cli; calls: string[][] } {
  const calls: string[][] = [];
  const asNodes = (n: RunNode | null | undefined) => ok(JSON.stringify({ nodes: n ? [{ id: n.id, properties: n.properties }] : [] }));
  const cli: Cli = (args) => {
    calls.push(args);
    const [, verb] = args;
    if (verb === "query") {
      if (world.queryFails) return { ok: false, stdout: "", stderr: "daemon down" };
      if (args[args.indexOf("--type") + 1] === "issue") return ok(JSON.stringify({ nodes: world.heldIssue ? [{ id: "issue-1", properties: {} }] : [] }));
      const filters = JSON.parse(args[args.indexOf("--filters") + 1]) as { property?: string; value?: string; type: string }[];
      const kind = filters.find((f) => f.property === "kind")?.value;
      if (kind === "baseline") {
        const suite = filters.find((f) => f.property === "suite")?.value ?? "";
        return asNodes(world.baselines !== undefined && suite in world.baselines ? world.baselines[suite] : world.baseline);
      }
      const byIssue = filters.some((f) => f.type === "relationship");
      return asNodes(byIssue ? world.measuringResult : world.result);
    }
    if (verb === "relationship" && args[2] === "get") {
      const type = args[args.indexOf("--type") + 1];
      if (type === "compared_against") return asNodes(world.comparedAgainst ? ({ id: world.comparedAgainst, properties: {} } as RunNode) : null);
      return asNodes({ id: "issue-1", properties: {} });
    }
    if (verb === "node" && args[2] === "batch-get") return asNodes(world.byId?.[args[args.indexOf("--id") + 1]]);
    if (verb === "node" && args[2] === "create") return ok(JSON.stringify({ id: "new-baseline" }));
    return ok();
  };
  return { cli, calls };
}

const git = (over: Partial<Git> = {}): Git => ({ isAncestor: () => true, differs: () => false, ...over });
const reach = (suite = "routing") => ({ prUrl: PR, head: HEAD, files: [`scripts/eval/fixtures/${suite}.ts`] });

const baseline = run("base-1", [scenario("a"), scenario("b", { passedAll: false, passedReps: 1 })]);
const goodResult = run("res-1", [scenario("a"), scenario("b", { passedAll: false, passedReps: 2 })]);
const good = (): World => ({ baseline, result: goodResult, comparedAgainst: "base-1" });

describe("checkEvalResults", () => {
  test("a pull request that reaches no suite needs no eval and reads nothing", () => {
    const { cli, calls } = cliFor({});
    expect(checkEvalResults({ prUrl: PR, head: HEAD, files: ["README.md", "scripts/merge-pr.ts"] }, cli, git())).toEqual([]);
    expect(calls).toEqual([]);
  });

  test("passes a result from the branch, compared with the current baseline, with no regression", () => {
    const passedWith = new Map();
    expect(checkEvalResults({ ...reach(), passedWith }, cliFor(good()).cli, git())).toEqual([]);
    expect(passedWith.get("routing")).toBe("res-1");
  });

  test("refuses a suite with no result, naming the suite and the command", () => {
    const [r] = checkEvalResults(reach(), cliFor({ ...good(), result: null }).cli, git());
    expect(r).toMatchObject({ suite: "routing", command: "bun run eval routing" });
    expect(r.reason).toContain("no routing eval result");
  });

  test("checks every suite a change reaches", () => {
    const refusals = checkEvalResults({ prUrl: PR, head: HEAD, files: ["packages/skill/SKILL.md"] }, cliFor({ ...good(), result: null }).cli, git());
    expect(refusals.map((r) => r.suite)).toEqual(["routing", "agent", "decisions", "grounding", "tasks"]);
  });

  test("accepts a result that links no pull request but measures an issue the pull request holds", () => {
    const world = { ...good(), result: null, heldIssue: true, measuringResult: goodResult };
    expect(checkEvalResults(reach(), cliFor(world).cli, git())).toEqual([]);
  });

  test("refuses a result that measures a held issue at a commit whose suite paths differ from the head", () => {
    const world = { ...good(), result: null, heldIssue: true, measuringResult: goodResult };
    const [r] = checkEvalResults(reach(), cliFor(world).cli, git({ isAncestor: () => false, differs: () => true }));
    expect(r.reason).toContain("no longer in this pull request's history");
  });

  test("refuses a pull request with no linked result when no issue holding it has a result", () => {
    const world = { ...good(), result: null, heldIssue: true, measuringResult: null };
    expect(checkEvalResults(reach(), cliFor(world).cli, git())[0].reason).toContain("no routing eval result");
  });

  test("refuses a result whose commit this checkout does not have", () => {
    const [r] = checkEvalResults(reach(), cliFor(good()).cli, git({ isAncestor: () => null, differs: () => null }));
    expect(r.reason).toContain("does not have");
  });

  test("refuses when the suite's mapped paths changed after the result's commit, and asks git about those paths only", () => {
    let asked: string[] = [];
    const [r] = checkEvalResults(reach(), cliFor(good()).cli, git({ differs: (_f, _t, paths) => ((asked = paths), true) }));
    expect(r.reason).toContain("changed what the routing suite reaches");
    expect(asked).toContain("scripts/eval/fixtures/routing.ts");
    expect(asked).not.toContain("scripts/eval/fixtures/tasks.ts");
  });

  test("ignores a difference outside the mapped paths, and the guidance stamp", () => {
    const stamped = run("res-1", goodResult.properties.scenarios ? JSON.parse(goodResult.properties.scenarios as string) : [], { guidance: "{\"stale\":true}" });
    expect(checkEvalResults(reach(), cliFor({ ...good(), result: stamped }).cli, git())).toEqual([]);
  });

  test("refuses a result compared against an older baseline than the current one", () => {
    const [r] = checkEvalResults(reach(), cliFor({ ...good(), comparedAgainst: "base-0" }).cli, git());
    expect(r.reason).toContain("not the current routing baseline base-1");
    expect(r.command).toContain("rebase on origin/main");
  });

  test("refuses a scenario that passed every baseline rep and now fails", () => {
    const result = run("res-2", [scenario("a", { passedAll: false, passedReps: 2 }), scenario("b")]);
    const [r] = checkEvalResults(reach(), cliFor({ ...good(), result }).cli, git());
    expect(r.reason).toContain("a passed every baseline rep and now fails");
  });

  test("a scenario that errors out in every rep counts as a regression", () => {
    const result = run("res-2", [scenario("a", { scoredReps: 0, passedReps: 0, passedAll: false }), scenario("b")]);
    expect(checkEvalResults(reach(), cliFor({ ...good(), result }).cli, git())[0].reason).toContain("errored out");
  });

  test("a scenario removed from the fixtures is refused", () => {
    const result = run("res-2", [scenario("b")]);
    expect(checkEvalResults(reach(), cliFor({ ...good(), result }).cli, git())[0].reason).toContain("a was removed");
  });

  test("a scenario that failed on the baseline may keep failing or vanish", () => {
    const result = run("res-2", [scenario("a")]);
    expect(checkEvalResults(reach(), cliFor({ ...good(), result }).cli, git())).toEqual([]);
  });

  test("a regression recorded as accepted with sign-off passes", () => {
    const result = run("res-2", [scenario("a", { passedAll: false, passedReps: 2 })], {
      accepted_regressions: JSON.stringify([{ id: "a", approved_by: "the user", reason: "traded for b" }]),
    });
    expect(checkEvalResults(reach(), cliFor({ ...good(), result }).cli, git())).toEqual([]);
  });

  test("a sign-off for one scenario does not pass another", () => {
    const result = run("res-2", [scenario("a", { passedAll: false, passedReps: 2 })], { accepted_regressions: JSON.stringify([{ id: "zzz" }]) });
    expect(checkEvalResults(reach(), cliFor({ ...good(), result }).cli, git())).toHaveLength(1);
  });

  test("a suite with no baseline passes a result that compared with none", () => {
    expect(checkEvalResults(reach(), cliFor({ result: goodResult, baseline: null, comparedAgainst: null }).cli, git())).toEqual([]);
  });

  test("refuses when the graph cannot be read, rather than passing", () => {
    expect(checkEvalResults(reach(), cliFor({ queryFails: true }).cli, git())[0].reason).toContain("daemon down");
  });
});

describe("after a rebase, the stored result of each suite is judged on its own", () => {
  // A rebase gives the branch new commits, so the commit a result was run at is no longer in its history.
  const rebased = (over: Partial<Git> = {}): Git => git({ isAncestor: () => false, ...over });

  test("accepts the stored result when nothing under the suite's paths differs from the head", () => {
    const passedWith = new Map();
    expect(checkEvalResults({ ...reach(), passedWith }, cliFor(good()).cli, rebased())).toEqual([]);
    expect(passedWith.get("routing")).toBe("res-1");
  });

  test("refuses a suite whose paths main changed, naming the suite and the rebase, and accepts the other suites", () => {
    const files = ["scripts/eval/fixtures/seed-helpers.ts"]; // reaches grounding and tasks
    const movedByMain = rebased({ differs: (_f, _t, paths) => paths.includes("scripts/eval/fixtures/tasks.ts") });
    const passedWith = new Map();
    const refusals = checkEvalResults({ prUrl: PR, head: HEAD, files, passedWith }, cliFor(good()).cli, movedByMain);
    expect(refusals.map((r) => r.suite)).toEqual(["tasks"]);
    expect(refusals[0].reason).toContain("a rebase moved what the tasks suite reaches");
    expect(refusals[0].command).toBe("bun run eval tasks");
    expect([...passedWith.keys()]).toEqual(["grounding"]);
  });

  test("refuses a suite whose baseline main re-recorded, naming the suite and the baseline, and accepts the other suites", () => {
    const files = ["scripts/eval/fixtures/seed-helpers.ts"];
    const world: World = { ...good(), baselines: { tasks: run("base-9", [scenario("a")]) } };
    const refusals = checkEvalResults({ prUrl: PR, head: HEAD, files }, cliFor(world).cli, rebased());
    expect(refusals.map((r) => r.suite)).toEqual(["tasks"]);
    expect(refusals[0].reason).toContain("main re-recorded the tasks baseline");
    expect(refusals[0].reason).toContain("base-9");
    expect(refusals[0].command).toContain("rebase on origin/main");
  });
});

describe("a flip on main is not a regression", () => {
  test("a scenario that flipped in the baseline may keep flipping or fail every rep", () => {
    const flipping = run("base-2", [scenario("a"), scenario("b", { passedAll: false, passedReps: 2, flipped: true })]);
    for (const now of [scenario("b", { passedAll: false, passedReps: 1, flipped: true }), scenario("b", { passedAll: false, passedReps: 0 })]) {
      const result = run("res-2", [scenario("a"), now]);
      expect(checkEvalResults(reach(), cliFor({ baseline: flipping, result, comparedAgainst: "base-2" }).cli, git())).toEqual([]);
    }
  });

  test("a scenario that passed every baseline rep and fails now is still refused", () => {
    const result = run("res-2", [scenario("a", { passedAll: false, passedReps: 2, flipped: true }), scenario("b")]);
    const [r] = checkEvalResults(reach(), cliFor({ ...good(), result }).cli, git());
    expect(r.reason).toContain("a passed every baseline rep and now fails");
  });
});

describe("gitIn on a branch rebased onto a moved main", () => {
  const sh = (cwd: string, ...args: string[]) => {
    const r = Bun.spawnSync(["git", "-C", cwd, "-c", "user.name=t", "-c", "user.email=t@example.com", ...args], { stdout: "pipe", stderr: "pipe" });
    if (r.exitCode !== 0) throw new Error(`git ${args.join(" ")}: ${r.stderr.toString()}`);
    return r.stdout.toString().trim();
  };
  const write = (cwd: string, file: string, text: string) => {
    mkdirSync(dirname(join(cwd, file)), { recursive: true });
    writeFileSync(join(cwd, file), text);
  };
  const lines = (tag: string, n: number) => Array.from({ length: n }, (_, i) => `${tag}${i}`).join("\n") + "\n";

  /** main moves by `moveMain` after the branch forked; the branch then rebases onto it. */
  function rebasedRepo(moveMain: (dir: string) => void): { dir: string; stale: string; head: string } {
    const dir = mkdtempSync(join(tmpdir(), "merge-check-git-"));
    sh(dir, "init", "-q", "-b", "main");
    write(dir, "scripts/eval/fixtures/routing.ts", lines("r", 12));
    write(dir, "scripts/eval/fixtures/tasks.ts", lines("t", 12));
    write(dir, "README.md", "x\n");
    sh(dir, "add", "-A");
    sh(dir, "commit", "-q", "-m", "base");
    sh(dir, "checkout", "-q", "-b", "pr");
    write(dir, "scripts/eval/fixtures/routing.ts", "R-edit\n" + lines("r", 12));
    write(dir, "scripts/eval/fixtures/tasks.ts", "T-edit\n" + lines("t", 12));
    sh(dir, "commit", "-q", "-am", "pr change");
    const stale = sh(dir, "rev-parse", "HEAD");
    sh(dir, "checkout", "-q", "main");
    moveMain(dir);
    sh(dir, "add", "-A");
    sh(dir, "commit", "-q", "-m", "main moves");
    sh(dir, "checkout", "-q", "pr");
    sh(dir, "rebase", "-q", "main");
    return { dir, stale, head: sh(dir, "rev-parse", "HEAD") };
  }

  test("a main that moved nothing a suite depends on leaves every stored result valid", () => {
    const { dir, stale, head } = rebasedRepo((d) => write(d, "README.md", "changed on main\n"));
    try {
      const g = gitIn(dir);
      expect(g.isAncestor(stale, head)).toBe(false);
      const sha = stale;
      const stored = { ...goodResult, properties: { ...goodResult.properties, commit: { title: "t", url: `https://github.com/o/r/commit/${sha}` } } };
      const files = ["scripts/eval/fixtures/routing.ts", "scripts/eval/fixtures/tasks.ts"];
      expect(checkEvalResults({ prUrl: PR, head, files }, cliFor({ ...good(), result: stored }).cli, g)).toEqual([]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("a main that changed one suite's fixture refuses that suite only", () => {
    const { dir, stale, head } = rebasedRepo((d) => write(d, "scripts/eval/fixtures/tasks.ts", lines("t", 12) + "main-edit\n"));
    try {
      const stored = { ...goodResult, properties: { ...goodResult.properties, commit: { title: "t", url: `https://github.com/o/r/commit/${stale}` } } };
      const files = ["scripts/eval/fixtures/routing.ts", "scripts/eval/fixtures/tasks.ts"];
      const refusals = checkEvalResults({ prUrl: PR, head, files }, cliFor({ ...good(), result: stored }).cli, gitIn(dir));
      expect(refusals.map((r) => r.suite)).toEqual(["tasks"]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("a result whose commit this checkout does not have cannot be compared, and is refused as one the checkout does not have", () => {
    const { dir, head } = rebasedRepo((d) => write(d, "README.md", "changed on main\n"));
    try {
      const g = gitIn(dir);
      // SHA is a commit this repository never had: git fails on it, which is neither "same" nor "different".
      expect(g.differs(SHA, head, ["scripts/eval/fixtures/routing.ts"])).toBeNull();
      expect(g.isAncestor(SHA, head)).toBeNull();
      const refusals = checkEvalResults({ prUrl: PR, head, files: ["scripts/eval/fixtures/routing.ts"] }, cliFor(good()).cli, g);
      expect(refusals).toHaveLength(1);
      expect(refusals[0]).toMatchObject({ suite: "routing" });
      expect(refusals[0].reason).toContain("does not have");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("a pull request behind another in the merge stack", () => {
  const aheadResult = run("res-ahead", [scenario("a"), scenario("b", { passedAll: false, passedReps: 2 })]);
  const world = (comparedAgainst: string): World => ({ ...good(), comparedAgainst, byId: { "res-ahead": aheadResult } });

  test("is refused when its result was compared with the baseline the pull request ahead will replace", () => {
    const ahead = new Map([["routing" as const, "res-ahead"]]);
    const [r] = checkEvalResults({ ...reach(), ahead }, cliFor(world("base-1")).cli, git());
    expect(r.reason).toContain("ahead of it in the merge queue");
  });

  test("passes when its result was compared with the result that will become the baseline", () => {
    const ahead = new Map([["routing" as const, "res-ahead"]]);
    expect(checkEvalResults({ ...reach(), ahead }, cliFor(world("res-ahead")).cli, git())).toEqual([]);
  });

  test("a suite the pull request ahead does not reach is checked against the current baseline", () => {
    const ahead = new Map([["tasks" as const, "res-ahead"]]);
    expect(checkEvalResults({ ...reach(), ahead }, cliFor(world("base-1")).cli, git())).toEqual([]);
  });
});

describe("a pull request compared against the one ahead of it, after that one landed", () => {
  const scenarios = [scenario("a"), scenario("b", { passedAll: false, passedReps: 2 })];
  const aheadPr = "https://github.com/o/r/pull/8";
  // Promotion copies the landed result's measurements and pull request onto a new baseline node.
  const promoted = run("base-2", scenarios, { kind: "baseline", pull_request: { title: "ahead", url: aheadPr } });
  const aheadResult = run("res-ahead", scenarios, { kind: "pull_request_result", pull_request: { title: "ahead", url: aheadPr } });
  const world = (over: Partial<World> = {}): World => ({ baseline: promoted, result: goodResult, comparedAgainst: "res-ahead", byId: { "res-ahead": aheadResult }, ...over });

  test("passes when the current baseline was promoted from the result it was compared against", () => {
    expect(checkEvalResults(reach(), cliFor(world()).cli, git())).toEqual([]);
  });

  test("is refused when the compared result is not what the baseline was promoted from", () => {
    const other = run("res-other", [scenario("a")], { kind: "pull_request_result", pull_request: { title: "ahead", url: aheadPr } });
    const [r] = checkEvalResults(reach(), cliFor(world({ comparedAgainst: "res-other", byId: { "res-other": other } })).cli, git());
    expect(r.reason).toContain("not the current routing baseline base-2");
  });

  test("is refused when the compared result belongs to a pull request that never landed", () => {
    const ejected = run("res-ahead", scenarios, { kind: "pull_request_result", pull_request: { title: "x", url: "https://github.com/o/r/pull/99" } });
    const [r] = checkEvalResults(reach(), cliFor(world({ byId: { "res-ahead": ejected } })).cli, git());
    expect(r.reason).toContain("not the current routing baseline");
  });
});

describe("helpers", () => {
  test("regressions ignores setup scenarios and ones that did not pass the baseline", () => {
    expect(regressions([scenario("s", { setup: true }), scenario("f", { passedAll: false })], [])).toEqual([]);
  });
  test("commitShaOf reads a full SHA only", () => {
    expect(commitShaOf({ commit: { url: `https://x/commit/${SHA}` } })).toBe(SHA);
    expect(commitShaOf({ commit: { url: "https://x/commit/abc" } })).toBeNull();
    expect(commitShaOf({})).toBeNull();
  });
  test("acceptedRegressions reads ids and objects, and nothing from bad JSON", () => {
    expect([...acceptedRegressions({ accepted_regressions: JSON.stringify(["a", { id: "b" }, 3]) })]).toEqual(["a", "b"]);
    expect(acceptedRegressions({ accepted_regressions: "not json" }).size).toBe(0);
  });
});

describe("promoteResults", () => {
  const landed = { title: "abc1234 Subject", url: "https://github.com/o/r/commit/" + "c".repeat(40) };

  test("a landed result becomes the baseline, superseding the previous one and keeping the issue link", () => {
    const { cli, calls } = cliFor(good());
    const out = promoteResults(cli, { prUrl: PR, files: ["scripts/eval/fixtures/routing.ts"], landed });
    expect(out).toEqual({ promoted: [{ suite: "routing", id: "new-baseline" }], failed: [] });
    const create = calls.find((c) => c[1] === "node" && c[2] === "create") as string[];
    const props = JSON.parse(create[create.indexOf("--properties") + 1]);
    expect(props).toMatchObject({ kind: "baseline", scenarios: goodResult.properties.scenarios, commit: landed });
    expect(props.accepted_regressions).toBeUndefined();
    const links = calls.filter((c) => c[0] === "relationship" && c[1] === "create").map((c) => `${c[c.indexOf("--type") + 1]}:${c[c.indexOf("--to") + 1]}`);
    expect(links).toEqual(["supersedes:base-1", "measures:issue-1"]);
  });

  test("promotes nothing for a pull request that reaches no suite", () => {
    const { cli, calls } = cliFor(good());
    expect(promoteResults(cli, { prUrl: PR, files: ["README.md"], landed })).toEqual({ promoted: [], failed: [] });
    expect(calls).toEqual([]);
  });

  test("says so, and does not throw, when the graph cannot be read", () => {
    const out = promoteResults(cliFor({ queryFails: true }).cli, { prUrl: PR, files: ["scripts/eval/fixtures/routing.ts"], landed });
    expect(out.promoted).toEqual([]);
    expect(out.failed[0].reason).toContain("daemon down");
  });

  test("a suite whose result cannot be read does not stop the suites after it", () => {
    const out = promoteResults(cliFor({ queryFails: true }).cli, { prUrl: PR, files: ["packages/skill/SKILL.md"], landed });
    expect(out.failed.map((f) => f.suite)).toEqual(["routing", "agent", "decisions", "grounding", "tasks"]);
  });
});
