// Covers `bun run worktree`: each test builds a throwaway origin and clone in
// a temporary directory, so real git runs against a repository that is not
// this one, and the install step is injected so no `bun install` runs.
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { $ } from "bun";
import { existsSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createWorktree, invalidNameReason, parseWorktreeList, removeWorktree, WorktreeError } from "./worktree";

let dir: string;
let clone: string;

async function git(cwd: string, ...args: string[]): Promise<string> {
  return (await $`git -c core.hooksPath=/dev/null ${args}`.cwd(cwd).quiet().text()).trim();
}

beforeEach(async () => {
  dir = realpathSync(mkdtempSync(join(tmpdir(), "worktree-test-")));
  const origin = join(dir, "origin.git");
  clone = join(dir, "clone");
  await $`git init --quiet --bare --initial-branch=main ${origin}`.quiet();
  await $`git clone --quiet ${origin} ${clone}`.quiet();
  await git(clone, "config", "user.email", "test@example.com");
  await git(clone, "config", "user.name", "Test");
  writeFileSync(join(clone, "README"), "one\n");
  await git(clone, "add", "README");
  await git(clone, "commit", "--quiet", "-m", "first");
  await git(clone, "push", "--quiet", "origin", "HEAD:main");
});

afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
});

const quiet = () => {};

describe("createWorktree", () => {
  test("creates .worktrees/<name> on worktree-<name> from origin/main and installs there", async () => {
    // origin/main moves past the clone's main: the worktree starts from origin's.
    const other = join(dir, "other");
    await $`git clone --quiet ${join(dir, "origin.git")} ${other}`.quiet();
    await git(other, "config", "user.email", "test@example.com");
    await git(other, "config", "user.name", "Test");
    writeFileSync(join(other, "README"), "two\n");
    await git(other, "commit", "--quiet", "-am", "second");
    await git(other, "push", "--quiet", "origin", "HEAD:main");

    const installed: string[] = [];
    const path = await createWorktree({
      cwd: clone,
      name: "issue-1-thing",
      install: async (p) => void installed.push(p),
      log: quiet,
    });

    expect(path).toBe(join(clone, ".worktrees", "issue-1-thing"));
    expect(installed).toEqual([path]);
    expect(await git(path, "branch", "--show-current")).toBe("worktree-issue-1-thing");
    expect(await git(path, "rev-parse", "HEAD")).toBe(await git(clone, "rev-parse", "origin/main"));
    // No upstream, so a bare `git push` cannot land on main.
    const upstream = await $`git rev-parse --abbrev-ref @{upstream}`.cwd(path).quiet().nothrow();
    expect(upstream.exitCode).not.toBe(0);
  });

  test("puts the worktree under the primary checkout when run from another worktree", async () => {
    const first = await createWorktree({ cwd: clone, name: "a", install: async () => {}, log: quiet });
    const second = await createWorktree({ cwd: first, name: "b", install: async () => {}, log: quiet });
    expect(second).toBe(join(clone, ".worktrees", "b"));
  });

  test("refuses a name that already exists and names its path", async () => {
    const path = await createWorktree({ cwd: clone, name: "dup", install: async () => {}, log: quiet });
    const again = createWorktree({ cwd: clone, name: "dup", install: async () => {}, log: quiet });
    await expect(again).rejects.toThrow(WorktreeError);
    await expect(again).rejects.toThrow(path);
  });

  test("refuses when the branch is checked out elsewhere and names that path", async () => {
    const elsewhere = join(dir, "elsewhere");
    await git(clone, "worktree", "add", "--quiet", "-b", "worktree-moved", elsewhere, "origin/main");
    const attempt = createWorktree({ cwd: clone, name: "moved", install: async () => {}, log: quiet });
    await expect(attempt).rejects.toThrow(`already exists at ${elsewhere}`);
  });

  test("refuses an invalid name before touching git", async () => {
    await expect(createWorktree({ cwd: clone, name: "../x", install: async () => {}, log: quiet })).rejects.toThrow(
      WorktreeError,
    );
    expect(existsSync(join(clone, ".worktrees"))).toBe(false);
  });
});

describe("removeWorktree", () => {
  test("removes the checkout and its local branch, even with uncommitted changes", async () => {
    const path = await createWorktree({ cwd: clone, name: "gone", install: async () => {}, log: quiet });
    writeFileSync(join(path, "scratch"), "x\n");
    await removeWorktree({ cwd: clone, name: "gone", log: quiet });
    expect(existsSync(path)).toBe(false);
    expect(await git(clone, "branch", "--list", "worktree-gone")).toBe("");
  });

  test("refuses a name with no worktree or branch", async () => {
    await expect(removeWorktree({ cwd: clone, name: "never", log: quiet })).rejects.toThrow("No worktree named");
  });
});

describe("invalidNameReason", () => {
  test("accepts an issue name and rejects separators, leading dots and the gate's name", () => {
    expect(invalidNameReason("issue-46d0c0a3-worktree-script")).toBeNull();
    expect(invalidNameReason("a/b")).not.toBeNull();
    expect(invalidNameReason("..")).not.toBeNull();
    expect(invalidNameReason("-x")).not.toBeNull();
    expect(invalidNameReason("_gate")).toContain("merge gate");
    expect(invalidNameReason("x".repeat(65))).not.toBeNull();
    // Names git refuses as a branch: a clean refusal, not a raw git error.
    expect(invalidNameReason("a..b")).not.toBeNull();
    expect(invalidNameReason("x.lock")).not.toBeNull();
    expect(invalidNameReason("x.")).not.toBeNull();
  });
});

describe("parseWorktreeList", () => {
  test("reads paths and branches, and leaves a detached entry without a branch", () => {
    const porcelain = [
      "worktree /repo\nHEAD abc\nbranch refs/heads/main",
      "worktree /repo/.worktrees/_gate\nHEAD def\ndetached",
      "worktree /repo/.worktrees/x\nHEAD 123\nbranch refs/heads/worktree-x\n",
    ].join("\n\n");
    expect(parseWorktreeList(porcelain)).toEqual([
      { path: "/repo", branch: "refs/heads/main" },
      { path: "/repo/.worktrees/_gate" },
      { path: "/repo/.worktrees/x", branch: "refs/heads/worktree-x" },
    ]);
  });
});
