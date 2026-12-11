#!/usr/bin/env bun
// `bun run worktree <name>` creates the isolated checkout an issue is worked
// in, the same way whatever harness the agent runs in:
//
//   bun run worktree <name>            creates .worktrees/<name> on branch
//                                      worktree-<name> from origin/main, runs
//                                      `bun install` there, prints its path
//   bun run worktree remove <name>     removes .worktrees/<name> and its local
//                                      branch, once its pull request has landed
//
// The checkout lives under the primary checkout's root, wherever the command
// is run from, so every worktree of the repository is in one place. The local
// branch is `worktree-<name>` and the remote branch is `<name>`: a pull
// request is pushed with `git push origin HEAD:<name>`, and the merge queue
// (merge-pr.ts) accepts either name as the PR's own branch.
//
// `bun install` in the new checkout installs node_modules and, through the
// postinstall, links the shared Rust tooling and writes the checkout's
// `.cargo/config.toml` with its own rustc-wrapper paths. The worktree is added
// with hooks off so the post-checkout hook's install does not run twice.
//
// Progress goes to stderr; stdout carries only the path, so a caller can take
// it with `$(bun run worktree <name>)`.

import { $ } from "bun";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

/** The directory, under the primary checkout's root, that holds every worktree. */
export const WORKTREES_DIR = ".worktrees";

/** Prefix of the local branch of a worktree; the remote branch has none. */
export const BRANCH_PREFIX = "worktree-";

/** Names under WORKTREES_DIR that tooling owns: the merge gate's checkout. */
const RESERVED_NAMES = new Set(["_gate"]);

/** git options that disable repository hooks. */
const NO_HOOKS = ["-c", "core.hooksPath=/dev/null"];

/**
 * Why `name` cannot name a worktree, or null when it can. A name becomes a
 * directory and a branch, so it takes letters, digits, `.`, `_` and `-` only.
 */
export function invalidNameReason(name: string): string | null {
  if (name === "") return "a name is required";
  if (name.length > 64) return "a name is at most 64 characters";
  if (!/^[A-Za-z0-9._-]+$/.test(name)) return "a name takes letters, digits, '.', '_' and '-' only";
  if (name.startsWith(".") || name.startsWith("-")) return "a name starts with a letter, digit or '_'";
  // The rest of git's branch-name rules (git check-ref-format) that these characters can break.
  if (name.includes("..")) return "a name has no '..'";
  if (name.endsWith(".") || name.endsWith(".lock")) return "a name does not end with '.' or '.lock'";
  if (RESERVED_NAMES.has(name)) return `'${name}' is reserved for the merge gate's checkout`;
  return null;
}

/** One entry of `git worktree list --porcelain`. */
export interface WorktreeEntry {
  path: string;
  /** The full ref checked out, such as `refs/heads/worktree-x`; absent when detached. */
  branch?: string;
}

export function parseWorktreeList(porcelain: string): WorktreeEntry[] {
  const entries: WorktreeEntry[] = [];
  for (const block of porcelain.split(/\n\n+/)) {
    const entry: Partial<WorktreeEntry> = {};
    for (const line of block.split("\n")) {
      if (line.startsWith("worktree ")) entry.path = line.slice("worktree ".length);
      else if (line.startsWith("branch ")) entry.branch = line.slice("branch ".length);
    }
    if (entry.path !== undefined) entries.push(entry as WorktreeEntry);
  }
  return entries;
}

/** The primary checkout's root, from any checkout of the repository. */
export async function primaryRoot(cwd: string): Promise<string> {
  const commonDir = (await $`git rev-parse --path-format=absolute --git-common-dir`.cwd(cwd).quiet().text()).trim();
  return dirname(resolve(commonDir));
}

export interface CreateOptions {
  /** Any directory inside a checkout of the repository. */
  cwd: string;
  name: string;
  /** Installs what the new checkout needs; `bun install` by default. */
  install?: (path: string) => Promise<void>;
  /** Progress output; stderr by default. */
  log?: (line: string) => void;
}

export class WorktreeError extends Error {}

async function branchExists(root: string, branch: string): Promise<boolean> {
  const out = await $`git show-ref --verify --quiet refs/heads/${branch}`.cwd(root).quiet().nothrow();
  return out.exitCode === 0;
}

async function worktreeList(root: string): Promise<WorktreeEntry[]> {
  return parseWorktreeList(await $`git worktree list --porcelain`.cwd(root).quiet().text());
}

async function bunInstall(path: string): Promise<void> {
  const proc = Bun.spawn(["bun", "install"], { cwd: path, stdio: ["ignore", 2, 2] });
  if ((await proc.exited) !== 0) {
    throw new WorktreeError(`bun install failed in ${path}; run it there again once the cause is fixed.`);
  }
}

/** Creates the worktree and returns its absolute path. */
export async function createWorktree(options: CreateOptions): Promise<string> {
  const { name } = options;
  const log = options.log ?? ((line: string) => console.error(line));
  const install = options.install ?? bunInstall;

  const reason = invalidNameReason(name);
  if (reason !== null) throw new WorktreeError(`Cannot use '${name}' as a worktree name: ${reason}.`);

  const root = await primaryRoot(options.cwd);
  const path = join(root, WORKTREES_DIR, name);
  const branch = `${BRANCH_PREFIX}${name}`;

  if (existsSync(path)) throw new WorktreeError(`A worktree named '${name}' already exists at ${path}.`);
  if (await branchExists(root, branch)) {
    const holder = (await worktreeList(root)).find((entry) => entry.branch === `refs/heads/${branch}`);
    throw new WorktreeError(
      holder === undefined
        ? `The branch ${branch} already exists, with no worktree. Delete it with \`git branch -D ${branch}\` or choose another name.`
        : `A worktree named '${name}' already exists at ${holder.path}.`,
    );
  }

  log(`▶ Fetching origin/main`);
  await $`git fetch origin main --quiet`.cwd(root).quiet();
  log(`▶ Creating ${path} on ${branch} from origin/main`);
  await $`git ${NO_HOOKS} worktree add --no-track -b ${branch} ${path} origin/main`.cwd(root).quiet();
  log(`▶ Installing dependencies in ${path}`);
  await install(path);
  return path;
}

export interface RemoveOptions {
  cwd: string;
  name: string;
  log?: (line: string) => void;
}

/**
 * Removes the worktree and its local branch. Uncommitted changes are
 * discarded: it is run once the pull request has landed, and the squash merge
 * carries the branch's commits.
 */
export async function removeWorktree(options: RemoveOptions): Promise<void> {
  const { name } = options;
  const log = options.log ?? ((line: string) => console.error(line));
  const reason = invalidNameReason(name);
  if (reason !== null) throw new WorktreeError(`Cannot use '${name}' as a worktree name: ${reason}.`);

  const root = await primaryRoot(options.cwd);
  const path = join(root, WORKTREES_DIR, name);
  const branch = `${BRANCH_PREFIX}${name}`;
  const registered = (await worktreeList(root)).some((entry) => resolve(entry.path) === resolve(path));
  const hasBranch = await branchExists(root, branch);
  if (!registered && !hasBranch) throw new WorktreeError(`No worktree named '${name}' exists at ${path}.`);

  if (registered) {
    log(`▶ Removing ${path}`);
    await $`git ${NO_HOOKS} worktree remove --force ${path}`.cwd(root).quiet();
  }
  if (hasBranch) {
    log(`▶ Deleting the local branch ${branch}`);
    await $`git branch -D ${branch}`.cwd(root).quiet();
  }
}

const USAGE = "Usage: bun run worktree <name>\n       bun run worktree remove <name>";

async function main(argv: string[]): Promise<number> {
  try {
    if (argv.length === 1 && argv[0] !== "remove" && !argv[0].startsWith("-")) {
      console.log(await createWorktree({ cwd: process.cwd(), name: argv[0] }));
      return 0;
    }
    if (argv.length === 2 && argv[0] === "remove") {
      await removeWorktree({ cwd: process.cwd(), name: argv[1] });
      return 0;
    }
    console.error(USAGE);
    return 2;
  } catch (err) {
    if (err instanceof WorktreeError) {
      console.error(`✗ ${err.message}`);
      return 1;
    }
    throw err;
  }
}

if (import.meta.main) {
  process.exit(await main(process.argv.slice(2)));
}
