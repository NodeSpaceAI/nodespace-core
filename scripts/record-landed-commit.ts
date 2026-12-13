// After the merge queue lands a PR, records it on the NodeSpace issues the PR's
// description names: the squash commit is appended to each issue's `commits`
// field (written whole, so the list is read first), and `pull_request` is
// filled in when the issue has none. The status is never touched.
//
// Every issue id in the description is credited with the commit, so a
// description names only the issues the PR delivers.
//
// Best effort by design: the round may run on a machine with no NodeSpace
// daemon, and a landed PR must never be reported as failed over bookkeeping.
// What could not be recorded is returned, so the caller can say so. The write
// carries the version that was read, so a concurrent edit is reported instead
// of being overwritten.
import { $ } from "bun";

export interface Link {
  title: string;
  url: string;
}

export interface Outcome {
  /** Issues that now carry the landed commit. */
  recorded: string[];
  /** Nodes the PR names that should have carried it and could not be written. */
  failed: { id: string; reason: string }[];
  /** The commit that was to be recorded, for the report. */
  commit: Link | null;
}

/** Runs a command and returns its exit status, stdout and stderr (trimmed). */
export type Run = (command: string[]) => Promise<{ ok: boolean; stdout: string; stderr: string }>;

const UUID = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;
const NAMED = "the issues the PR names";
const MERGE_COMMIT_TRIES = 5;
const MERGE_COMMIT_WAIT_MS = 2000;

/** Every distinct node id a PR description mentions, lowercased, in order. */
export function nodeIdsIn(body: string): string[] {
  return [...new Set((body.match(UUID) ?? []).map((id) => id.toLowerCase()))];
}

/** `existing` plus `commit`, unless a commit with the same URL is already recorded. */
export function withCommit(existing: unknown, commit: Link): Link[] {
  const list = Array.isArray(existing) ? (existing as Link[]) : [];
  return list.some((c) => c?.url === commit.url) ? list : [...list, commit];
}

/**
 * The properties to write on an issue holding `properties`: its commit list
 * with `commit` in it and, when it has none, its pull request. Null when
 * nothing would change.
 */
export function propertiesToWrite(properties: Record<string, unknown>, commit: Link, pullRequest: Link): Record<string, unknown> | null {
  const write: Record<string, unknown> = {};
  const commits = withCommit(properties.commits, commit);
  if (commits.length !== (Array.isArray(properties.commits) ? properties.commits.length : 0)) write.commits = commits;
  if (properties.pull_request === undefined || properties.pull_request === null) write.pull_request = pullRequest;
  return Object.keys(write).length > 0 ? write : null;
}

/**
 * The human-readable cause from a failed command's output. For an anyhow error
 * chain (`Error: ...\n\nCaused by:\n    ...`) this keeps the cause lines —
 * dropping a bare `<Rpc> RPC failed` wrapper so the daemon's own message (such
 * as a Play rule refusal) is what the caller sees.
 */
export function reasonOf(result: { stdout: string; stderr: string }): string {
  const raw = result.stderr.trim() || result.stdout.trim();
  if (raw === "") return "no output";
  const match = /\r?\n\s*Caused by:\s*\r?\n/.exec(raw);
  if (!match) {
    return raw.split(/\r?\n/).find((line) => line.trim() !== "")?.trim() ?? "no output";
  }
  const head = raw.slice(0, match.index).split(/\r?\n/).find((line) => line.trim() !== "")?.trim() ?? "";
  const causeBody = raw.slice(match.index + match[0].length);
  const isNumbered = /^\s*0:\s/.test(causeBody);
  const causes: string[] = [];
  for (const line of causeBody.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (trimmed === "") continue;
    if (/^Stack backtrace:\s*$/.test(trimmed)) break;
    const numbered = isNumbered ? /^\d+:\s*(.*)$/.exec(trimmed) : null;
    if (numbered) {
      causes.push(numbered[1]);
    } else if (causes.length === 0) {
      causes.push(trimmed);
    } else {
      causes[causes.length - 1] += ` ${trimmed}`;
    }
  }
  const cause = causes.join(": ");
  if (cause === "") return head || "no output";
  if (head === "" || /\bRPC failed$/.test(head)) return cause;
  return `${head}: ${cause}`;
}

/** The real runner: Bun's `$` passes each argument as one argv entry, never through a shell. */
export const run: Run = async (command) => {
  const result = await $`${command}`.quiet().nothrow();
  return { ok: result.exitCode === 0, stdout: result.stdout.toString().trim(), stderr: result.stderr.toString().trim() };
};

async function readMergeCommit(
  pr: number,
  exec: Run,
  sleep: (ms: number) => Promise<unknown>
): Promise<{ title: string; url: string; body: string; oid: string } | string> {
  let reason = "";
  for (let tries = 1; tries <= MERGE_COMMIT_TRIES; tries++) {
    const view = await exec(["gh", "pr", "view", String(pr), "--json", "title,url,body,mergeCommit"]);
    if (view.ok) {
      const parsed = JSON.parse(view.stdout) as { title: string; url: string; body: string; mergeCommit: { oid: string } | null };
      if (parsed.mergeCommit?.oid) return { title: parsed.title, url: parsed.url, body: parsed.body ?? "", oid: parsed.mergeCommit.oid };
      reason = `GitHub does not report a merge commit for #${pr}`;
    } else {
      reason = reasonOf(view);
    }
    // Right after a merge GitHub can briefly not report the commit yet.
    if (tries < MERGE_COMMIT_TRIES) await sleep(MERGE_COMMIT_WAIT_MS);
  }
  return reason;
}

/**
 * Records the landed commit of `pr` on each issue its description names. A node
 * whose type declares no `commits` field (a task, a decision) or that does not
 * exist is not an issue and is skipped without a word. `exec` and `sleep` are
 * injected so every failure path can be tested.
 */
export async function recordLandedCommit(
  pr: number,
  repo: string,
  exec: Run = run,
  sleep: (ms: number) => Promise<unknown> = Bun.sleep,
  /** Nodes to credit besides the ones the description names, such as the tasks that hold the PR. */
  alsoIds: string[] = []
): Promise<Outcome> {
  const outcome: Outcome = { recorded: [], failed: [], commit: null };
  let landed: Awaited<ReturnType<typeof readMergeCommit>>;
  try {
    landed = await readMergeCommit(pr, exec, sleep);
  } catch (err) {
    landed = err instanceof Error ? err.message : String(err);
  }
  if (typeof landed === "string") {
    outcome.failed.push({ id: NAMED, reason: `could not read the merge commit of #${pr}: ${landed}` });
    return outcome;
  }
  const { title, url, body, oid } = landed;
  const commit: Link = { title: `${title} (#${pr})`, url: `https://github.com/${repo}/commit/${oid}` };
  outcome.commit = commit;

  const declaresCommits = new Map<string, boolean>();
  for (const id of new Set([...nodeIdsIn(body), ...alsoIds.map((i) => i.toLowerCase())])) {
    try {
      // A batch read returns the node's own fields, and names an id it does
      // not find instead of failing on it.
      const batch = await exec(["nodespace", "node", "batch-get", "--id", id, "--json"]);
      if (!batch.ok) {
        outcome.failed.push({ id, reason: reasonOf(batch) });
        continue;
      }
      const [read] = (JSON.parse(batch.stdout).nodes ?? []) as { node_type: string; version: number; properties?: Record<string, unknown> }[];
      if (read === undefined) continue;
      if (!declaresCommits.has(read.node_type)) {
        const schema = await exec(["nodespace", "schema", "get", read.node_type, "--json"]);
        if (!schema.ok) {
          outcome.failed.push({ id, reason: reasonOf(schema) });
          continue;
        }
        declaresCommits.set(read.node_type, ((JSON.parse(schema.stdout).fields ?? []) as { name: string }[]).some((f) => f.name === "commits"));
      }
      if (!declaresCommits.get(read.node_type)) continue;

      const write = propertiesToWrite(read.properties ?? {}, commit, { title, url });
      if (write === null) {
        outcome.recorded.push(id);
        continue;
      }
      const update = await exec(["nodespace", "node", "update", id, "--version", String(read.version), "--properties", JSON.stringify(write)]);
      if (update.ok) outcome.recorded.push(id);
      else outcome.failed.push({ id, reason: reasonOf(update) });
    } catch (err) {
      outcome.failed.push({ id, reason: err instanceof Error ? err.message : String(err) });
    }
  }
  return outcome;
}
