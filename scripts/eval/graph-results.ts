/**
 * Eval results as records of the workspace graph.
 *
 * Every run of a suite is an `eval-run` node ([Eval results are graph records
 * that gate a merge](nodespace://3c88fc64-76de-4e58-84fd-65c88583b7f5)): a
 * `baseline`, measured on main, or a `pull_request_result`, which links the
 * baseline it was compared with. A new baseline `supersedes` the one before it
 * and keeps its links, so the history shows which change moved the numbers.
 *
 * This module talks to the workspace daemon through the `nodespace` command,
 * never to the eval's isolated daemon: `bun run eval` runs it in its own
 * process, whose environment still names the workspace. It starts no daemon
 * and runs no model.
 */

import { spawnSync } from "node:child_process";
import { REPO_ROOT } from "./env.ts";
import { toBaseline, type Baseline } from "./baseline.ts";
import type { EvalResults } from "./types.ts";

export const EVAL_RUN_TYPE = "eval-run";

/** A command's outcome: its exit status and trimmed output. */
export interface CliResult {
  ok: boolean;
  stdout: string;
  stderr: string;
}

/** Runs `nodespace <args>` against the workspace daemon. */
export type Cli = (args: string[]) => CliResult;

/** The `nodespace` command on the PATH, or the one `NS_WORKSPACE_BIN` names. */
export const workspaceCli: Cli = (args) => {
  const r = spawnSync(process.env.NS_WORKSPACE_BIN ?? "nodespace", args, { encoding: "utf8" });
  return { ok: r.status === 0, stdout: (r.stdout ?? "").trim(), stderr: (r.stderr ?? r.error?.message ?? "").trim() };
};

/** A link field: a title and an absolute URL. */
export interface Link {
  title: string;
  url: string;
}

/** The kind of an `eval-run` node. */
export type RunKind = "baseline" | "pull_request_result";

/** A suite's current baseline, as read from the graph. */
export interface BaselineNode {
  id: string;
  properties: Record<string, unknown>;
}

function failure(what: string, r: CliResult): Error {
  const why = (r.stderr || r.stdout).split("\n").find((l) => l.trim() !== "") ?? "no output";
  return new Error(`${what}: ${why}`);
}

function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function nodesOf(stdout: string): Record<string, unknown>[] {
  const parsed = parseJson(stdout) as { nodes?: Record<string, unknown>[] } | null;
  return Array.isArray(parsed?.nodes) ? parsed.nodes : [];
}

/**
 * The suite's current baseline: the newest `baseline` run of the suite, since
 * each new baseline supersedes the one before. Null when the suite has none.
 * Throws when the graph cannot be read, so a run never goes unmeasured by
 * accident, which also covers a workspace without the `eval-run` type.
 */
export function currentBaseline(cli: Cli, suite: string): BaselineNode | null {
  const r = cli([
    "--json",
    "query",
    "--type",
    EVAL_RUN_TYPE,
    "--filters",
    JSON.stringify([
      { type: "property", operator: "equals", property: "suite", value: suite },
      { type: "property", operator: "equals", property: "kind", value: "baseline" },
    ]),
    "--sorting",
    JSON.stringify([{ field: "created_at", direction: "desc" }]),
    "--limit",
    "1",
  ]);
  if (!r.ok) throw failure(`could not read the ${suite} baseline from the workspace`, r);
  const node = nodesOf(r.stdout)[0];
  if (node === undefined) return null;
  return { id: String(node.id), properties: (node.properties ?? {}) as Record<string, unknown> };
}

function jsonField(properties: Record<string, unknown>, name: string): unknown {
  const v = properties[name];
  return typeof v === "string" ? parseJson(v) : null;
}

/**
 * The baseline file the runner compares with: the verdicts of a baseline node
 * in the shape `readBaselineReliability` reads. Null when the node carries no
 * scenarios.
 */
export function baselineFile(node: BaselineNode): { aggregate: { reps: number; scenarios: unknown[] } } | null {
  const scenarios = jsonField(node.properties, "scenarios");
  const reps = node.properties.runs;
  if (!Array.isArray(scenarios) || typeof reps !== "number") return null;
  return { aggregate: { reps, scenarios } };
}

/** The ids of the scenarios a baseline records as failing on main. */
export function knownFailureIds(node: BaselineNode): string[] {
  const known = jsonField(node.properties, "known_failures");
  if (!Array.isArray(known)) return [];
  return known.flatMap((k) => (typeof (k as { id?: unknown })?.id === "string" ? [(k as { id: string }).id] : []));
}

/** The properties of an `eval-run` node for `results`, which was run as `suite`. */
export function runProperties(
  suite: string,
  kind: RunKind,
  baseline: Baseline,
  commit: Link,
  pullRequest: Link | null,
): Record<string, unknown> {
  return {
    suite,
    kind,
    model: baseline.provenance.model,
    context_size: baseline.provenance.nCtx,
    runs: baseline.aggregate.reps,
    scenarios: JSON.stringify(baseline.aggregate.scenarios),
    known_failures: JSON.stringify(baseline.knownFailures),
    runtime_ms: baseline.timing.totalMs,
    guidance: JSON.stringify(baseline.provenance.guidance),
    commit,
    ...(pullRequest === null ? {} : { pull_request: pullRequest }),
  };
}

/** What a run records and what it links. */
export interface RunRecord {
  suite: string;
  kind: RunKind;
  results: EvalResults;
  commit: Link;
  pullRequest: Link | null;
  /** The issue whose change the run measured, when known. */
  issueId: string | null;
  /** The baseline a pull request result was compared with. */
  comparedAgainst: string | null;
  /** The baseline a new baseline replaces. */
  supersedes: string | null;
  /** The issues tracking scenarios that fail on main, linked from a baseline. */
  knownFailureIssues: string[];
}

/** Write the run as a node with its links; returns its id. Throws with what was written so far. */
export function recordRun(cli: Cli, run: RunRecord): string {
  const baseline = toBaseline(run.results);
  const title =
    run.kind === "baseline"
      ? `${run.suite} baseline at ${run.commit.title.split(" ")[0]}`
      : `${run.suite} result at ${run.commit.title.split(" ")[0]}`;
  const created = cli([
    "--json",
    "node",
    "create",
    "--type",
    EVAL_RUN_TYPE,
    "--content",
    title,
    "--properties",
    JSON.stringify(runProperties(run.suite, run.kind, baseline, run.commit, run.pullRequest)),
  ]);
  if (!created.ok) throw failure("could not write the eval run", created);
  const id = (parseJson(created.stdout) as { id?: string } | null)?.id;
  if (typeof id !== "string") throw new Error(`could not read the new eval run's id from: ${created.stdout}`);
  const links: [string, string][] = [];
  if (run.issueId !== null) links.push(["measures", run.issueId]);
  if (run.comparedAgainst !== null) links.push(["compared_against", run.comparedAgainst]);
  if (run.supersedes !== null) links.push(["supersedes", run.supersedes]);
  for (const issue of run.knownFailureIssues) links.push(["known_failure_issues", issue]);
  for (const [type, to] of links) {
    const r = cli(["relationship", "create", "--from", id, "--type", type, "--to", to]);
    if (!r.ok) throw failure(`eval run ${id} was written but its ${type} link to ${to} was not`, r);
  }
  return id;
}

/** The issue id a branch named `issue-<first 8 hex of the id>-...` belongs to, or null. */
export function issueIdPrefixOf(branch: string): string | null {
  return branch.replace(/^worktree-/, "").match(/^issue-([0-9a-f]{8})(?:-|$)/)?.[1] ?? null;
}

/** The full id of the one issue whose id starts with `prefix`, or null when none or several do. */
export function issueIdForPrefix(cli: Cli, prefix: string): string | null {
  const r = cli([
    "--json",
    "query",
    "--type",
    "issue",
    "--filters",
    JSON.stringify([{ type: "metadata", operator: "contains", property: "id", value: prefix }]),
  ]);
  if (!r.ok) return null;
  const ids = nodesOf(r.stdout)
    .map((n) => String(n.id))
    .filter((id) => id.startsWith(prefix));
  return ids.length === 1 ? ids[0] : null;
}

function git(args: string[]): string | null {
  const r = spawnSync("git", ["-C", REPO_ROOT, ...args], { encoding: "utf8" });
  return r.status === 0 ? r.stdout.trim() : null;
}

/** The current branch's name, or null when HEAD is detached. */
export function currentBranch(): string | null {
  const b = git(["rev-parse", "--abbrev-ref", "HEAD"]);
  return b === null || b === "HEAD" ? null : b;
}

/** The code host's page for a commit of this repository: its full SHA as a link. */
export function commitLink(sha: string): Link {
  const origin = (git(["remote", "get-url", "origin"]) ?? "").replace(/\.git$/, "");
  const https = origin.startsWith("git@") ? origin.replace(/^git@([^:]+):/, "https://$1/") : origin;
  const subject = git(["log", "-1", "--format=%s", sha]) ?? sha.slice(0, 7);
  return { title: `${sha.slice(0, 7)} ${subject}`, url: `${https}/commit/${sha}` };
}

/** The URL of pull request `number`, or null when GitHub does not know it. */
export function pullRequestUrl(
  number: number,
  gh: (args: string[]) => { status: number | null; stdout: string } = (args) => spawnSync("gh", args, { cwd: REPO_ROOT, encoding: "utf8" }),
): string | null {
  const r = gh(["pr", "view", String(number), "--json", "url"]);
  if (r.status !== 0) return null;
  const url = (parseJson(r.stdout) as { url?: unknown } | null)?.url;
  return typeof url === "string" ? url : null;
}

/**
 * The pull request of the current branch, or null when there is none or `gh`
 * cannot say. It looks the branch up by its remote name: an issue worktree's
 * local branch is `worktree-<name>`, created without upstream, while the
 * pull request's head is `<name>`, so a bare `gh pr view` finds nothing.
 */
export function currentPullRequest(
  branch: string | null = currentBranch(),
  gh: (args: string[]) => { status: number | null; stdout: string } = (args) => spawnSync("gh", args, { cwd: REPO_ROOT, encoding: "utf8" }),
): Link | null {
  if (branch === null) return null;
  const r = gh(["pr", "view", branch.replace(/^worktree-/, ""), "--json", "title,url"]);
  if (r.status !== 0) return null;
  const parsed = parseJson(r.stdout) as { title?: string; url?: string } | null;
  return typeof parsed?.title === "string" && typeof parsed.url === "string"
    ? { title: parsed.title, url: parsed.url }
    : null;
}
