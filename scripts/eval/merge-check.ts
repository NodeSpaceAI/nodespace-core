/**
 * The merge check for eval results: what `bun run merge` asks of a pull request
 * that reaches the local agent
 * ([Eval results are graph records that gate a merge](nodespace://3c88fc64-76de-4e58-84fd-65c88583b7f5)).
 *
 * For each suite the pull request reaches (the map in `scope.ts`, the same one
 * `bun run eval --suites` prints), the newest pull request result of that suite
 * must
 * 1. exist,
 * 2. still describe the branch: nothing under the suite's mapped paths differs
 *    between the commit the result was run at and the pull request's head (the
 *    guidance stamps in the result are provenance only). The commit need not be
 *    in the head's history: a rebase onto a `main` that changed nothing the suite
 *    reaches gives the branch new commits and leaves the measured code as it was,
 *    so the stored result stands. A `main` that changed those paths leaves a
 *    difference, and the suite is refused alone,
 * 3. have been compared against the baseline the suite will have when this pull
 *    request lands: the current one, or, for a pull request behind another that
 *    reaches the same suite in the merge stack, that pull request's result
 *    (`bun run eval <suite> --on-top-of <PR#>` records the comparison, which
 *    still holds once that pull request has landed and its result became the
 *    baseline). A `main` that re-recorded the suite's baseline since refuses
 *    that suite alone,
 * 4. fail no scenario that passed every rep of that baseline, lose none of its
 *    scenarios, and leave none unscored, unless the result records the
 *    regression as accepted with the user's sign-off. A scenario that did not
 *    pass every baseline rep (it flips on `main`, or fails there) is a known
 *    flip or failure, never a regression.
 *
 * It reads the workspace graph and git and runs no model. A refusal names the
 * suite, the reason and the command to run.
 */

import { spawnSync } from "node:child_process";
import { currentBaseline, EVAL_RUN_TYPE, type BaselineNode, type Cli } from "./graph-results.ts";
import { pathsForSuite, suitesForPaths, type EvalSuite } from "./scope.ts";

/** Why one suite of a pull request cannot merge, and what to run. */
export interface Refusal {
  suite: EvalSuite;
  reason: string;
  command: string;
}

/** What git says about a commit and a head, run in the checkout that holds the pull request's head. */
export interface Git {
  /** Whether `ancestor` is an ancestor of `head`; null when git cannot tell (the commit is unknown here). Only words a refusal. */
  isAncestor(ancestor: string, head: string): boolean | null;
  /** Whether `from` and `to` differ under `paths`; null when git cannot tell. */
  differs(from: string, to: string, paths: string[]): boolean | null;
}

/** Git in the repository at `cwd`. */
export function gitIn(cwd: string): Git {
  const run = (args: string[]) => spawnSync("git", ["-C", cwd, ...args], { encoding: "utf8" }).status;
  return {
    isAncestor: (ancestor, head) => {
      const status = run(["merge-base", "--is-ancestor", ancestor, head]);
      return status === 0 ? true : status === 1 ? false : null;
    },
    differs: (from, to, paths) => {
      const status = run(["diff", "--quiet", from, to, "--", ...paths]);
      return status === 0 ? false : status === 1 ? true : null;
    },
  };
}

/** One pull request's place in the merge stack. */
export interface CheckInput {
  /** The pull request's URL, which its results link. */
  prUrl: string;
  /** The pull request's own head commit. */
  head: string;
  /** The files the pull request changes against main. */
  files: readonly string[];
  /**
   * For each suite a pull request ahead of this one in the stack reaches, the
   * id of the result that pull request lands with. It becomes the baseline
   * when that pull request lands, so this result must have been compared
   * against it.
   */
  ahead?: ReadonlyMap<EvalSuite, string>;
  /** Filled with the id of the result each suite passed with, for the pull requests behind this one. */
  passedWith?: Map<EvalSuite, string>;
}

/** An `eval-run` node as the check reads it. */
export interface RunNode {
  id: string;
  properties: Record<string, unknown>;
}

interface Scenario {
  id: string;
  setup?: boolean;
  passedAll?: boolean;
  scoredReps?: number;
}

function parse(text: unknown): unknown {
  if (typeof text !== "string") return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function nodes(stdout: string): RunNode[] {
  const parsed = parse(stdout) as { nodes?: { id: string; properties?: Record<string, unknown> }[] } | null;
  return (parsed?.nodes ?? []).map((n) => ({ id: String(n.id), properties: n.properties ?? {} }));
}

const scenariosOf = (run: RunNode): Scenario[] | null => {
  const parsed = parse(run.properties.scenarios);
  return Array.isArray(parsed) ? (parsed as Scenario[]) : null;
};

/** The full SHA at the end of a commit link's URL, or null. */
export function commitShaOf(properties: Record<string, unknown>): string | null {
  const url = (properties.commit as { url?: unknown } | null | undefined)?.url;
  const sha = typeof url === "string" ? /\/commit\/([0-9a-f]{40})\/?$/.exec(url)?.[1] : undefined;
  return sha ?? null;
}

/** The scenario ids a result records as accepted regressions, with the user's sign-off. */
export function acceptedRegressions(properties: Record<string, unknown>): Set<string> {
  const parsed = parse(properties.accepted_regressions);
  if (!Array.isArray(parsed)) return new Set();
  return new Set(
    parsed.flatMap((a: unknown) => {
      const id = typeof a === "string" ? a : (a as { id?: unknown } | null)?.id;
      return typeof id === "string" ? [id] : [];
    }),
  );
}

/**
 * The scenarios of `result` that regress against `baseline`: a scenario that
 * passed every scored rep on the baseline and now fails a rep, was not scored
 * in any rep (it errored out), or is gone. Setup scenarios are not results.
 */
export function regressions(baseline: Scenario[], result: Scenario[]): { id: string; what: string }[] {
  const now = new Map(result.map((s) => [s.id, s]));
  const out: { id: string; what: string }[] = [];
  for (const before of baseline) {
    if (before.setup || before.passedAll !== true) continue;
    const cur = now.get(before.id);
    if (cur === undefined) out.push({ id: before.id, what: "was removed from the suite's fixtures" });
    else if (cur.setup) continue;
    else if ((cur.scoredReps ?? 0) === 0) out.push({ id: before.id, what: "was not scored in any rep (it errored out)" });
    else if (cur.passedAll !== true) out.push({ id: before.id, what: "passed every baseline rep and now fails" });
  }
  return out;
}

function readRun(cli: Cli, id: string): RunNode | string {
  const r = cli(["--json", "node", "batch-get", "--id", id]);
  if (!r.ok) return `could not read eval run ${id}: ${(r.stderr || r.stdout).split("\n")[0]}`;
  return nodes(r.stdout)[0] ?? `eval run ${id} no longer exists`;
}

/** The newest pull request result of `suite` that links the pull request, or null; a string when the graph cannot be read. */
export function newestResult(cli: Cli, suite: EvalSuite, prUrl: string): RunNode | null | string {
  const r = cli([
    "--json",
    "query",
    "--type",
    EVAL_RUN_TYPE,
    "--filters",
    JSON.stringify([
      { type: "property", operator: "equals", property: "suite", value: suite },
      { type: "property", operator: "equals", property: "kind", value: "pull_request_result" },
      { type: "property", operator: "equals", property: "pull_request.url", value: prUrl, stored: true },
    ]),
    "--sorting",
    JSON.stringify([{ field: "created_at", direction: "desc" }]),
    "--limit",
    "1",
  ]);
  if (!r.ok) return `could not read the ${suite} results from the workspace: ${(r.stderr || r.stdout).split("\n")[0]}`;
  return nodes(r.stdout)[0] ?? viaHeldIssue(cli, suite, prUrl);
}

/**
 * The newest pull request result of `suite` that links no pull request but
 * `measures` an issue the pull request holds, or null: a run made before the
 * pull request was opened. Its commit is checked against the pull request's
 * history like any other result's.
 */
function viaHeldIssue(cli: Cli, suite: EvalSuite, prUrl: string): RunNode | null | string {
  const held = cli([
    "--json",
    "query",
    "--type",
    "issue",
    "--filters",
    JSON.stringify([{ type: "property", operator: "equals", property: "pull_request.url", value: prUrl, stored: true }]),
  ]);
  if (!held.ok) return `could not read the issues holding ${prUrl}: ${(held.stderr || held.stdout).split("\n")[0]}`;
  for (const issue of nodes(held.stdout)) {
    const r = cli([
      "--json",
      "query",
      "--type",
      EVAL_RUN_TYPE,
      "--filters",
      JSON.stringify([
        { type: "property", operator: "equals", property: "suite", value: suite },
        { type: "property", operator: "equals", property: "kind", value: "pull_request_result" },
        { type: "relationship", operator: "equals", path: ["measures"], node_id: issue.id },
      ]),
      "--sorting",
      JSON.stringify([{ field: "created_at", direction: "desc" }]),
      "--limit",
      "1",
    ]);
    if (!r.ok) return `could not read the ${suite} results of issue ${issue.id}: ${(r.stderr || r.stdout).split("\n")[0]}`;
    const found = nodes(r.stdout)[0];
    if (found !== undefined) return found;
  }
  return null;
}

/** The id of the baseline `result` was compared against, or null when it was compared with none. */
function comparedAgainst(cli: Cli, result: RunNode): string | null | string[] {
  const r = cli(["--json", "relationship", "get", result.id, "--type", "compared_against"]);
  if (!r.ok) return [`could not read what eval run ${result.id} was compared against: ${(r.stderr || r.stdout).split("\n")[0]}`];
  return nodes(r.stdout)[0]?.id ?? null;
}

/** The pull request URL a result or baseline links, or null. */
const pullRequestUrlOf = (properties: Record<string, unknown>): string | null => {
  const url = (properties.pull_request as { url?: unknown } | null | undefined)?.url;
  return typeof url === "string" ? url : null;
};

/**
 * Whether `baseline` is the result `comparedId` after it landed: promotion
 * copies the result's measurements and pull request onto a new baseline node,
 * so a pull request that was compared against the result of the one ahead of
 * it (`bun run eval <suite> --on-top-of <PR#>`) was compared against this
 * baseline even though the node's id differs.
 */
function promotedFrom(cli: Cli, baseline: RunNode, comparedId: string): boolean {
  const source = readRun(cli, comparedId);
  if (typeof source === "string" || source.properties.kind !== "pull_request_result") return false;
  const url = pullRequestUrlOf(baseline.properties);
  return url !== null && url === pullRequestUrlOf(source.properties) && baseline.properties.scenarios === source.properties.scenarios;
}

const rerun = (suite: EvalSuite) => `rebase on origin/main, then run \`bun run eval ${suite}\` and push`;

/**
 * Why `input`'s pull request cannot merge for the suites it reaches; empty when
 * it can, which includes a pull request that reaches no suite.
 */
export function checkEvalResults(input: CheckInput, cli: Cli, git: Git): Refusal[] {
  const refusals: Refusal[] = [];
  for (const suite of suitesForPaths([...input.files])) {
    const refuse = (reason: string, command = `bun run eval ${suite}`) => refusals.push({ suite, reason, command });

    const result = newestResult(cli, suite, input.prUrl);
    if (typeof result === "string") {
      refuse(result);
      continue;
    }
    if (result === null) {
      refuse(`this pull request has no ${suite} eval result`);
      continue;
    }

    // Produced from the branch.
    const sha = commitShaOf(result.properties);
    if (sha === null) {
      refuse(`result ${result.id} names no commit`);
      continue;
    }
    const differs = git.differs(sha, input.head, pathsForSuite(suite));
    if (differs !== false) {
      const ancestor = git.isAncestor(sha, input.head);
      refuse(
        differs === null
          ? `result ${result.id} was run at ${sha.slice(0, 8)}, which this checkout does not have (was it pushed?)`
          : ancestor === true
            ? `the branch changed what the ${suite} suite reaches after result ${result.id} was run at ${sha.slice(0, 8)}`
            : `a rebase moved what the ${suite} suite reaches: result ${result.id} was run at ${sha.slice(0, 8)}, which is no longer in this pull request's history, and the suite's paths differ between that commit and the head (main changed them, or the branch did)`,
        `bun run eval ${suite}`,
      );
      continue;
    }

    // Compared against the baseline this pull request will land on.
    let expected: RunNode | null;
    const aheadId = input.ahead?.get(suite);
    if (aheadId !== undefined) {
      const node = readRun(cli, aheadId);
      if (typeof node === "string") {
        refuse(node);
        continue;
      }
      expected = node;
    } else {
      let current: BaselineNode | null;
      try {
        current = currentBaseline(cli, suite);
      } catch (err) {
        refuse(err instanceof Error ? err.message : String(err));
        continue;
      }
      expected = current;
    }
    const compared = comparedAgainst(cli, result);
    if (Array.isArray(compared)) {
      refuse(compared[0]);
      continue;
    }
    const landedAhead = aheadId === undefined && expected !== null && compared !== null && expected.id !== compared && promotedFrom(cli, expected, compared);
    if ((expected?.id ?? null) !== compared && !landedAhead) {
      refuse(
        aheadId !== undefined
          ? `result ${result.id} was compared against ${compared ?? "no baseline"}, but a pull request ahead of it in the merge queue will change the ${suite} baseline to ${aheadId}; it can be run once that one has landed`
          : `main re-recorded the ${suite} baseline: result ${result.id} was compared against ${compared ?? "no baseline"}, not the current ${suite} baseline ${expected?.id ?? "(none)"}`,
        rerun(suite),
      );
      continue;
    }

    // No regression against it.
    if (expected === null) {
      input.passedWith?.set(suite, result.id);
      continue;
    }
    const before = scenariosOf(expected);
    const now = scenariosOf(result);
    if (before === null || now === null) {
      refuse(`the ${before === null ? "baseline" : "result"} carries no scenarios to compare`);
      continue;
    }
    const accepted = acceptedRegressions(result.properties);
    const lost = regressions(before, now).filter((r) => !accepted.has(r.id));
    if (lost.length > 0) {
      refuse(
        `${lost.map((r) => `${r.id} ${r.what}`).join("; ")}. Fix it and rerun, or, with the user's sign-off, record it in the accepted_regressions of eval run ${result.id}`,
      );
      continue;
    }
    input.passedWith?.set(suite, result.id);
  }
  return refusals;
}

/** A refusal as the line the merge prints and the comment it posts. */
export function describeRefusal(r: Refusal): string {
  return `the ${r.suite} eval: ${r.reason}. Next: ${r.command}.`;
}

/** What promoting the results of a landed pull request did. */
export interface Promotion {
  /** The new baselines, one per suite reached, by suite. */
  promoted: { suite: EvalSuite; id: string }[];
  /** Suites that should have a new baseline and could not be given one, with why. */
  failed: { suite: EvalSuite; reason: string }[];
}

/**
 * A landed pull request's results become the baselines of the suites it
 * reached: a new `baseline` node with the result's measurements, its pull
 * request and the issues it measured, which supersedes the baseline before it.
 * The commit it names is the one that landed, since the squash merge dropped
 * the commit the eval ran at. Best effort: a failure is returned, never thrown,
 * so a landed pull request is not reported as failed over this.
 */
export function promoteResults(
  cli: Cli,
  input: { prUrl: string; files: readonly string[]; landed: { title: string; url: string } },
): Promotion {
  const out: Promotion = { promoted: [], failed: [] };
  for (const suite of suitesForPaths([...input.files])) {
    const fail = (reason: string) => out.failed.push({ suite, reason });
    try {
      const result = newestResult(cli, suite, input.prUrl);
      if (typeof result === "string") {
        fail(result);
        continue;
      }
      if (result === null) {
        fail("no result to promote");
        continue;
      }
      const previous = currentBaseline(cli, suite);
      const { accepted_regressions: _signedOff, ...measured } = result.properties;
      const created = cli([
        "--json",
        "node",
        "create",
        "--type",
        EVAL_RUN_TYPE,
        "--content",
        `${suite} baseline at ${input.landed.title.split(" ")[0]}`,
        "--properties",
        JSON.stringify({ ...measured, kind: "baseline", commit: input.landed }),
      ]);
      const id = (parse(created.stdout) as { id?: unknown } | null)?.id;
      if (!created.ok || typeof id !== "string") {
        fail(`could not write the baseline: ${(created.stderr || created.stdout).split("\n")[0]}`);
        continue;
      }
      out.promoted.push({ suite, id });
      const links: [string, string][] = [];
      if (previous !== null) links.push(["supersedes", previous.id]);
      const measures = cli(["--json", "relationship", "get", result.id, "--type", "measures"]);
      if (measures.ok) for (const issue of nodes(measures.stdout)) links.push(["measures", issue.id]);
      for (const [type, to] of links) {
        const r = cli(["relationship", "create", "--from", id, "--type", type, "--to", to]);
        if (!r.ok) fail(`baseline ${id} was written but its ${type} link to ${to} was not: ${(r.stderr || r.stdout).split("\n")[0]}`);
      }
    } catch (err) {
      fail(err instanceof Error ? err.message : String(err));
    }
  }
  return out;
}
