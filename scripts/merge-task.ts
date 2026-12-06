// The merge gate's side of a task's life in NodeSpace. A task (an `issue`) that
// passed review is `ready_to_merge` and holds its pull request; that status is
// what tells the gate to merge the pull request. When the pull request lands
// the task becomes `done`, and when it is ejected the task goes back to
// `changes_requested` with the reason as a note under it.
//
// The queue and the lock stay in git (./merge-queue.ts); NodeSpace only holds
// the task. Everything here is best effort: a round may run on a machine with
// no NodeSpace daemon, and that must never change whether a PR merges. What
// could not be written is returned so the caller can say so.
import { type Run, run } from "./record-landed-commit";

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

/** The first line of a command's error output, which is the part that says what went wrong. */
function reasonOf(result: { stdout: string; stderr: string }): string {
  return (result.stderr || result.stdout).split("\n").find((line) => line.trim() !== "")?.trim() ?? "no output";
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

const waitingOn = (pr: number, repo: string, exec: Run) =>
  issuesWhere(exec, [stored("pull_request.url", "equals", prUrl(repo, pr)), stored("status", "in", ["in_review", "ready_to_merge"])]);

/** The ids of the tasks waiting on PR `pr`, so the landed commit can be recorded on each; empty when they cannot be read. */
export async function tasksWaitingOn(pr: number, repo: string, exec: Run = run): Promise<string[]> {
  try {
    const rows = await waitingOn(pr, repo, exec);
    return typeof rows === "string" ? [] : rows.map((row) => row.id);
  } catch {
    return [];
  }
}

/** Moves every task holding PR `pr` that is waiting on it to `to`, writing `note` under each when given. */
async function moveTasks(pr: number, repo: string, to: "done" | "changes_requested", note: string | null, exec: Run): Promise<TaskReport> {
  const report: TaskReport = { moved: [], failed: [] };
  const url = prUrl(repo, pr);
  let rows: IssueRow[] | string;
  try {
    rows = await waitingOn(pr, repo, exec);
  } catch (err) {
    rows = err instanceof Error ? err.message : String(err);
  }
  if (typeof rows === "string") {
    report.failed.push({ id: `the tasks holding ${url}`, reason: rows });
    return report;
  }
  for (const row of rows) {
    try {
      // The write carries the version that was read, so a concurrent edit is reported, not overwritten.
      const set = await exec(["nodespace", "node", "set-status", row.id, to, "--version", String(row.version)]);
      if (!set.ok) {
        report.failed.push({ id: row.id, reason: reasonOf(set) });
        continue;
      }
      report.moved.push(row.id);
      if (note !== null) {
        const written = await exec(["nodespace", "node", "create", "--type", "text", "--parent", row.id, "--content", note]);
        if (!written.ok) report.failed.push({ id: row.id, reason: `moved, but the reason was not written: ${reasonOf(written)}` });
      }
    } catch (err) {
      report.failed.push({ id: row.id, reason: err instanceof Error ? err.message : String(err) });
    }
  }
  return report;
}

/** A landed PR leaves its tasks done. */
export function reportLanded(pr: number, repo: string, exec: Run = run): Promise<TaskReport> {
  return moveTasks(pr, repo, "done", null, exec);
}

/** An ejected PR leaves its tasks in changes requested, with the reason under each. */
export function reportEjected(pr: number, repo: string, reason: string, exec: Run = run): Promise<TaskReport> {
  return moveTasks(pr, repo, "changes_requested", `Merge queue: #${pr} was taken out of the queue — ${reason}`, exec);
}
