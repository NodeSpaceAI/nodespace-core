// The merge gate's side of a task's life in NodeSpace. A task (an `issue`) that
// passed review is `ready_to_merge` and holds its pull request; that status is
// what tells the gate to merge the pull request. Running `bun run merge` on a
// pull request moves its tasks from `in_review` or `changes_requested` to
// `ready_to_merge`. When the pull request lands the task becomes `done`, and
// when it is ejected the task goes back to `changes_requested` with the reason
// as a comment on it.
//
// The queue and the lock stay in git (./merge-queue.ts); NodeSpace only holds
// the task. Everything here is best effort: a round may run on a machine with
// no NodeSpace daemon, and that must never change whether a PR merges. What
// could not be written is returned so the caller can say so.
import { reasonOf, type Run, run } from "./record-landed-commit";

/** A task the gate reported on, or could not. */
export interface TaskReport {
  /** Tasks that were moved. */
  moved: string[];
  /** Tasks that should have been moved and could not be, with why. */
  failed: { id: string; reason: string }[];
}

interface IssueRow {
  id: string;
  version: number;
  pullRequest: string;
}

interface FreshIssue {
  version: number;
  status: string | null;
  pullRequest: string | null;
}

const WAITING_STATUSES: readonly string[] = ["in_review", "ready_to_merge"];

/** The statuses from which taking a pull request into the merge gate marks its task ready to merge. */
const REVIEWED_STATUSES: readonly string[] = ["in_review", "changes_requested"];

/**
 * Whether a failed `set-status` failed on an optimistic-concurrency version
 * conflict — either the CLI's formatted notice ("has changed since it was
 * read") or the daemon's raw Aborted status ("Version conflict").
 */
export function isVersionConflict(reason: string): boolean {
  if (/^FailedPrecondition:\s*Play rule\b/i.test(reason)) return false;
  return /\bversion conflict\b/i.test(reason) || /has changed since it was read/i.test(reason);
}

/** Reads one issue's current version, status and pull request URL, or returns the failure reason. */
async function readIssue(exec: Run, id: string): Promise<FreshIssue | null | string> {
  const result = await exec(["nodespace", "node", "batch-get", "--id", id, "--json"]);
  if (!result.ok) return reasonOf(result);
  const parsed = JSON.parse(result.stdout) as {
    nodes?: { version: number; properties?: { status?: string; pull_request?: { url?: string } | null } }[];
  };
  const [node] = parsed.nodes ?? [];
  if (node === undefined) return null;
  const props = node.properties;
  return {
    version: node.version,
    status: typeof props?.status === "string" ? props.status : null,
    pullRequest: typeof props?.pull_request?.url === "string" ? props.pull_request.url : null,
  };
}

/** The PR number a pull request URL ends in, or null when it is not one. */
export function prNumberOf(url: string): number | null {
  const match = /\/pull\/(\d+)\/?$/.exec(url);
  return match ? Number(match[1]) : null;
}

/** The URL of PR `pr` of `repo` ("owner/name"). */
export function prUrl(repo: string, pr: number): string {
  return `https://github.com/${repo}/pull/${pr}`;
}

async function issuesWhere(exec: Run, filters: unknown[]): Promise<IssueRow[] | string> {
  const result = await exec(["nodespace", "query", "--type", "issue", "--json", "--limit", "200", "--filters", JSON.stringify(filters)]);
  if (!result.ok) return reasonOf(result);
  const parsed = JSON.parse(result.stdout) as { nodes?: { id: string; version: number; properties?: { pull_request?: { url?: string } | null } }[] };
  return (parsed.nodes ?? []).map((n) => ({ id: n.id, version: n.version, pullRequest: n.properties?.pull_request?.url ?? "" }));
}

const stored = (property: string, operator: "equals" | "in", value: unknown) => ({ type: "property", operator, property, value, stored: true });

/**
 * The PR numbers of `repo` held by tasks that are `ready_to_merge`, in the
 * order the query returns them. A task whose pull request is not of this repo
 * names nothing to merge here and is left out. Returns the reason when the
 * queue could not be read.
 */
export async function readyPullRequests(repo: string, exec: Run = run): Promise<number[] | string> {
  let rows: IssueRow[] | string;
  try {
    rows = await issuesWhere(exec, [stored("status", "equals", "ready_to_merge")]);
  } catch (err) {
    return err instanceof Error ? err.message : String(err);
  }
  if (typeof rows === "string") return rows;
  return rows.flatMap((row) => {
    const pr = prNumberOf(row.pullRequest);
    return pr !== null && row.pullRequest === prUrl(repo, pr) ? [pr] : [];
  });
}

const holding = (pr: number, repo: string, statuses: readonly string[], exec: Run) =>
  issuesWhere(exec, [stored("pull_request.url", "equals", prUrl(repo, pr)), stored("status", "in", statuses)]);

const waitingOn = (pr: number, repo: string, exec: Run) => holding(pr, repo, WAITING_STATUSES, exec);

/** The ids of the tasks waiting on PR `pr`, so the landed commit can be recorded on each; empty when they cannot be read. */
export async function tasksWaitingOn(pr: number, repo: string, exec: Run = run): Promise<string[]> {
  try {
    const rows = await waitingOn(pr, repo, exec);
    return typeof rows === "string" ? [] : rows.map((row) => row.id);
  } catch {
    return [];
  }
}

/** Moves every task holding PR `pr` whose status is in `from` to `to`, adding `note` as a comment on each when given. */
async function moveTasks(
  pr: number,
  repo: string,
  to: "done" | "changes_requested" | "ready_to_merge",
  note: string | null,
  exec: Run,
  from: readonly string[] = WAITING_STATUSES
): Promise<TaskReport> {
  const report: TaskReport = { moved: [], failed: [] };
  const url = prUrl(repo, pr);
  let rows: IssueRow[] | string;
  try {
    rows = await holding(pr, repo, from, exec);
  } catch (err) {
    rows = err instanceof Error ? err.message : String(err);
  }
  if (typeof rows === "string") {
    report.failed.push({ id: `the tasks holding ${url}`, reason: rows });
    return report;
  }
  for (const row of rows) {
    try {
      // The write carries the version that was read, so a concurrent edit is
      // never overwritten blindly. On a version conflict, re-read once and
      // retry if the task is still waiting on this PR.
      let set = await exec(["nodespace", "node", "set-status", row.id, to, "--version", String(row.version)]);
      if (!set.ok) {
        const firstReason = reasonOf(set);
        if (!isVersionConflict(firstReason)) {
          report.failed.push({ id: row.id, reason: firstReason });
          continue;
        }
        const fresh = await readIssue(exec, row.id);
        if (typeof fresh === "string") {
          report.failed.push({ id: row.id, reason: fresh });
          continue;
        }
        if (fresh === null) {
          report.failed.push({ id: row.id, reason: "node no longer exists" });
          continue;
        }
        if (fresh.status === to) continue;
        if (fresh.status === null || !from.includes(fresh.status)) {
          report.failed.push({ id: row.id, reason: fresh.status === null ? "status was cleared" : `status changed to ${fresh.status}` });
          continue;
        }
        if (fresh.pullRequest !== url) {
          report.failed.push({ id: row.id, reason: fresh.pullRequest ? `pull request changed to ${fresh.pullRequest}` : "pull request was cleared" });
          continue;
        }
        set = await exec(["nodespace", "node", "set-status", row.id, to, "--version", String(fresh.version)]);
        if (!set.ok) {
          report.failed.push({ id: row.id, reason: reasonOf(set) });
          continue;
        }
      }
      report.moved.push(row.id);
      if (note !== null) {
        const written = await exec(["nodespace", "comment", "add", row.id, "--content", note]);
        if (!written.ok) report.failed.push({ id: row.id, reason: `moved, but the reason was not written: ${reasonOf(written)}` });
      }
    } catch (err) {
      report.failed.push({ id: row.id, reason: err instanceof Error ? err.message : String(err) });
    }
  }
  return report;
}

/** Taking PR `pr` into the merge gate leaves its reviewed tasks ready to merge; a task in any other status is left alone. */
export function reportQueued(pr: number, repo: string, exec: Run = run): Promise<TaskReport> {
  return moveTasks(pr, repo, "ready_to_merge", null, exec, REVIEWED_STATUSES);
}

/** A landed PR leaves its tasks done. */
export function reportLanded(pr: number, repo: string, exec: Run = run): Promise<TaskReport> {
  return moveTasks(pr, repo, "done", null, exec);
}

/** An ejected PR leaves its tasks in changes requested, with the reason as a comment on each. */
export function reportEjected(pr: number, repo: string, reason: string, exec: Run = run): Promise<TaskReport> {
  return moveTasks(pr, repo, "changes_requested", `Merge queue: #${pr} was taken out of the queue — ${reason}`, exec);
}
