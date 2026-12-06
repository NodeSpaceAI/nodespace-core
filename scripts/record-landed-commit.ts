// After the merge queue lands a PR, records it on the NodeSpace issues the PR's
// description names: the squash commit is appended to each issue's `commits`
// field (written whole, so the list is read first), and `pull_request` is
// filled in when the issue has none. The status is never touched.
//
// Best effort by design: the round may run on a machine with no NodeSpace
// daemon, and a landed PR must never be reported as failed over bookkeeping.
// What could not be recorded is returned, so the caller can say so.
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

const UUID = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;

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

async function text(command: ReturnType<typeof $>): Promise<{ ok: boolean; out: string }> {
  const result = await command.quiet().nothrow();
  return { ok: result.exitCode === 0, out: `${result.stdout}${result.stderr}`.trim() };
}

/**
 * Records the landed commit of `pr` on each issue its description names. A node
 * whose type declares no `commits` field (a task, a decision) or that does not
 * exist is not an issue and is skipped without a word.
 */
export async function recordLandedCommit(pr: number, repo: string): Promise<Outcome> {
  const outcome: Outcome = { recorded: [], failed: [], commit: null };
  const view = await text($`gh pr view ${pr} --json title,url,body,mergeCommit`);
  if (!view.ok) return outcome;
  const { title, url, body, mergeCommit } = JSON.parse(view.out) as {
    title: string;
    url: string;
    body: string;
    mergeCommit: { oid: string } | null;
  };
  if (!mergeCommit?.oid) return outcome;
  const commit: Link = { title: `${title} (#${pr})`, url: `https://github.com/${repo}/commit/${mergeCommit.oid}` };
  outcome.commit = commit;

  const declaresCommits = new Map<string, boolean>();
  for (const id of nodeIdsIn(body ?? "")) {
    const node = await text($`nodespace node get ${id} --json`);
    if (!node.ok) {
      if (!node.out.includes("NotFound")) outcome.failed.push({ id, reason: node.out.split("\n").pop() ?? "read failed" });
      continue;
    }
    const read = JSON.parse(node.out) as { node_type: string; properties?: Record<string, unknown> };
    if (!declaresCommits.has(read.node_type)) {
      const schema = await text($`nodespace schema get ${read.node_type} --json`);
      declaresCommits.set(
        read.node_type,
        schema.ok && ((JSON.parse(schema.out).fields ?? []) as { name: string }[]).some((f) => f.name === "commits")
      );
    }
    if (!declaresCommits.get(read.node_type)) continue;

    const write = propertiesToWrite(read.properties ?? {}, commit, { title, url });
    if (write === null) {
      outcome.recorded.push(id);
      continue;
    }
    const update = await text($`nodespace node update ${id} --properties ${JSON.stringify(write)}`);
    if (update.ok) outcome.recorded.push(id);
    else outcome.failed.push({ id, reason: update.out.split("\n").pop() ?? "update failed" });
  }
  return outcome;
}
