// After the merge queue lands a PR, records the squash commit on the NodeSpace
// issues the PR's description names, as the `commits` field of each (the
// field is written whole, so the list is read first and extended).
//
// Best effort by design: the round may run on a machine with no NodeSpace
// daemon, and a landed PR must never be reported as failed over bookkeeping.
import { $ } from "bun";

export interface LandedCommit {
  title: string;
  url: string;
}

const UUID = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;

/** Every distinct node id a PR description mentions, lowercased, in order. */
export function nodeIdsIn(body: string): string[] {
  return [...new Set((body.match(UUID) ?? []).map((id) => id.toLowerCase()))];
}

/** `existing` plus `commit`, unless a commit with the same URL is already recorded. */
export function withCommit(existing: unknown, commit: LandedCommit): LandedCommit[] {
  const list = Array.isArray(existing) ? (existing as LandedCommit[]) : [];
  return list.some((c) => c?.url === commit.url) ? list : [...list, commit];
}

/**
 * Appends the landed commit of `pr` to each node its description names. A node
 * that is not an issue rejects the undeclared `commits` field and is skipped.
 * Returns the ids that were updated.
 */
export async function recordLandedCommit(pr: number, repo: string): Promise<string[]> {
  const view = await $`gh pr view ${pr} --json title,body,mergeCommit`.quiet().nothrow();
  if (view.exitCode !== 0) return [];
  const { title, body, mergeCommit } = JSON.parse(view.stdout.toString()) as {
    title: string;
    body: string;
    mergeCommit: { oid: string } | null;
  };
  if (!mergeCommit?.oid) return [];
  const commit: LandedCommit = { title: `${title} (#${pr})`, url: `https://github.com/${repo}/commit/${mergeCommit.oid}` };

  const recorded: string[] = [];
  for (const id of nodeIdsIn(body ?? "")) {
    const node = await $`nodespace node get ${id} --json`.quiet().nothrow();
    if (node.exitCode !== 0) continue;
    const commits = withCommit(JSON.parse(node.stdout.toString()).properties?.commits, commit);
    const update = await $`nodespace node update ${id} --property ${`commits=${JSON.stringify(commits)}`}`.quiet().nothrow();
    if (update.exitCode === 0) recorded.push(id);
  }
  return recorded;
}
