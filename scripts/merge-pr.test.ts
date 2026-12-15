// Covers the pure parts of scripts/merge-pr.ts, plus the replay of a PR onto
// main against real temporary repositories — that step's failure modes are
// git's, so only real git exercises them. The rest of the orchestration
// (gate, status, merge) drives GitHub and is exercised by running
// `bun run merge <PR#> --dry-run`.
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { afterEach, describe, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { $ } from "bun";
import { buildStack, isPrBranch, mergedNextSteps, parseArgs, replayCommits, staleCheckoutRefusal } from "./merge-pr";

// The per-test timeout of the tests that build real repositories, sized as a
// hang detector, not a speed limit: each runs a dozen or more git commands,
// which outlast bun's default 5 seconds on a loaded machine. The tests that
// run no git keep that default.
const GIT_TEST_TIMEOUT_MS = 60_000;

describe("replayCommits", () => {
  const repos: string[] = [];
  afterEach(() => {
    for (const dir of repos.splice(0)) rmSync(dir, { recursive: true, force: true });
  });

  async function git(cwd: string, ...args: string[]): Promise<string> {
    return (await $`git ${args}`.cwd(cwd).quiet().text()).trim();
  }

  async function commit(cwd: string, file: string, content: string, message: string): Promise<string> {
    writeFileSync(join(cwd, file), content);
    await git(cwd, "add", file);
    await git(cwd, "commit", "--quiet", "-m", message);
    return git(cwd, "rev-parse", "HEAD");
  }

  /**
   * A repo with a base commit, then `main` and `pr` diverging from it. Leaves
   * HEAD detached on main — where the gate starts a replay.
   */
  async function diverged(
    onMain: (cwd: string) => Promise<void>,
    onPr: (cwd: string) => Promise<void>
  ): Promise<{ cwd: string; main: string; prCommits: string[] }> {
    const cwd = mkdtempSync(join(tmpdir(), "merge-pr-replay-"));
    repos.push(cwd);
    await git(cwd, "init", "--quiet", "-b", "main");
    await git(cwd, "config", "user.email", "test@example.com");
    await git(cwd, "config", "user.name", "Test");
    await git(cwd, "config", "commit.gpgsign", "false");
    const base = await commit(cwd, "shared.txt", "one\n", "base");

    await git(cwd, "checkout", "--quiet", "-b", "pr");
    await onPr(cwd);
    const prCommits = (await git(cwd, "rev-list", "--reverse", `${base}..pr`)).split("\n").filter((c) => c);

    await git(cwd, "checkout", "--quiet", "main");
    await onMain(cwd);
    const main = await git(cwd, "rev-parse", "HEAD");
    await git(cwd, "checkout", "--quiet", "--detach", main);
    return { cwd, main, prCommits };
  }

  async function clean(cwd: string): Promise<void> {
    expect(await git(cwd, "status", "--porcelain")).toBe("");
    expect(existsSync(join(cwd, ".git", "sequencer"))).toBe(false);
    expect(existsSync(join(cwd, ".git", "CHERRY_PICK_HEAD"))).toBe(false);
  }

  test("replays onto main, touching only the PR's own files", async () => {
    const { cwd, main, prCommits } = await diverged(
      (c) => commit(c, "main-only.txt", "m\n", "main change").then(() => {}),
      (c) => commit(c, "pr-only.txt", "p\n", "pr change").then(() => {})
    );

    expect(await replayCommits(cwd, prCommits)).toEqual({ kind: "ok" });
    expect(await git(cwd, "rev-parse", "HEAD~1")).toBe(main);
    expect(readFileSync(join(cwd, "pr-only.txt"), "utf8")).toBe("p\n");
    expect(readFileSync(join(cwd, "main-only.txt"), "utf8")).toBe("m\n");
    await clean(cwd);
  }, GIT_TEST_TIMEOUT_MS);

  // The case `--empty=drop` existed for, on a git that lacks it: main already
  // carries the change under a different patch, so the pick comes out empty.
  test("keeps a commit that becomes empty against main instead of failing", async () => {
    const { cwd, prCommits } = await diverged(
      async (c) => {
        writeFileSync(join(c, "shared.txt"), "one\ntwo\n");
        writeFileSync(join(c, "other.txt"), "x\n");
        await git(c, "add", ".");
        await git(c, "commit", "--quiet", "-m", "main has the change and more");
      },
      (c) => commit(c, "shared.txt", "one\ntwo\n", "pr change").then(() => {})
    );

    expect(await replayCommits(cwd, prCommits)).toEqual({ kind: "ok" });
    expect(readFileSync(join(cwd, "shared.txt"), "utf8")).toBe("one\ntwo\n");
    await clean(cwd);
  }, GIT_TEST_TIMEOUT_MS);

  test("keeps a commit that was empty to begin with", async () => {
    const { cwd, prCommits } = await diverged(
      (c) => commit(c, "main-only.txt", "m\n", "main change").then(() => {}),
      (c) => git(c, "commit", "--quiet", "--allow-empty", "-m", "empty").then(() => {})
    );

    expect(await replayCommits(cwd, prCommits)).toEqual({ kind: "ok" });
    await clean(cwd);
  }, GIT_TEST_TIMEOUT_MS);

  test("reports a real conflict with its paths and leaves the checkout clean", async () => {
    const { cwd, main, prCommits } = await diverged(
      (c) => commit(c, "shared.txt", "main's line\n", "main edit").then(() => {}),
      (c) => commit(c, "shared.txt", "pr's line\n", "pr edit").then(() => {})
    );

    expect(await replayCommits(cwd, prCommits)).toEqual({ kind: "conflict", paths: ["shared.txt"] });
    expect(await git(cwd, "rev-parse", "HEAD")).toBe(main);
    await clean(cwd);
  }, GIT_TEST_TIMEOUT_MS);

  // The bug this guards: a usage error from an unsupported flag was reported
  // as "the rebase onto main conflicts", sending people after a conflict that
  // did not exist.
  test("reports a failure that is not a conflict as an error, with git's message", async () => {
    const { cwd } = await diverged(
      (c) => commit(c, "main-only.txt", "m\n", "main change").then(() => {}),
      (c) => commit(c, "pr-only.txt", "p\n", "pr change").then(() => {})
    );

    const missing = "0123456789abcdef0123456789abcdef01234567";
    const result = await replayCommits(cwd, [missing]);
    expect(result.kind).toBe("error");
    // git's own message, naming the object it could not find — not ours.
    if (result.kind === "error") {
      expect(result.message).toContain("fatal");
      expect(result.message).toContain(missing);
    }
    await clean(cwd);
  }, GIT_TEST_TIMEOUT_MS);
});

describe("isPrBranch", () => {
  test("matches the PR branch and its `bun run worktree` local name", () => {
    expect(isPrBranch("issue-12-fix", "issue-12-fix")).toBe(true);
    expect(isPrBranch("worktree-issue-12-fix", "issue-12-fix")).toBe(true);
  });

  test("does not match an unrelated branch that merely ends the same way", () => {
    expect(isPrBranch("other-issue-12-fix", "issue-12-fix")).toBe(false);
    expect(isPrBranch("main", "issue-12-fix")).toBe(false);
  });
});

describe("mergedNextSteps", () => {
  test("names the worktree script from the primary checkout, the pull and marking the task done, in that order", () => {
    const steps = mergedNextSteps("issue-12-fix");
    const order = [
      steps.indexOf("bun run worktree remove issue-12-fix"),
      steps.indexOf("primary checkout"),
      steps.indexOf("git pull origin main"),
      steps.indexOf("mark the task done"),
    ];
    expect(order.every((i) => i >= 0)).toBe(true);
    expect(order[1]).toBeLessThan(order[0]);
    expect(order[0]).toBeLessThan(order[2]);
    expect(order[2]).toBeLessThan(order[3]);
  });

  test("names the worktree, not the branch, when the PR's remote branch carries the worktree prefix", () => {
    const steps = mergedNextSteps("worktree-issue-12-fix");
    expect(steps).toContain("bun run worktree remove issue-12-fix`");
    expect(steps).not.toContain("worktree remove worktree-");
  });

  test("does not name ExitWorktree", () => {
    expect(mergedNextSteps("issue-12-fix")).not.toContain("ExitWorktree");
  });
});

describe("parseArgs", () => {
  test("reads the PR number", () => {
    expect(parseArgs(["3088"])).toEqual({ pr: 3088, dryRun: false, evalOnly: false });
  });

  test("reads --eval-only, which cannot be combined with --dry-run or --ready", () => {
    expect(parseArgs(["12", "--eval-only"])).toEqual({ pr: 12, dryRun: false, evalOnly: true });
    expect(() => parseArgs(["12", "--eval-only", "--dry-run"])).toThrow("usage");
    expect(() => parseArgs(["--ready", "--eval-only"])).toThrow("usage");
  });

  test("reads --dry-run in either position", () => {
    expect(parseArgs(["--dry-run", "12"])).toEqual({ pr: 12, dryRun: true, evalOnly: false });
    expect(parseArgs(["12", "--dry-run"])).toEqual({ pr: 12, dryRun: true, evalOnly: false });
  });

  test("--ready names no PR", () => {
    expect(parseArgs(["--ready"])).toEqual({ pr: null, dryRun: false, evalOnly: false });
    expect(parseArgs(["--ready", "--dry-run"])).toEqual({ pr: null, dryRun: true, evalOnly: false });
  });

  test("--ready with a PR number is refused", () => {
    expect(() => parseArgs(["--ready", "5"])).toThrow("usage: bun run merge <PR#>");
  });

  test.each([[[]], [["abc"]], [["0"]], [["-3"]], [["1.5"]], [["1", "2"]]])(
    "rejects %p with the usage line",
    (argv) => {
      expect(() => parseArgs(argv)).toThrow("usage: bun run merge <PR#>");
    }
  );
});

describe("buildStack", () => {
  let cwd: string;
  afterEach(() => {
    rmSync(cwd, { recursive: true, force: true });
  });

  async function git(...args: string[]): Promise<string> {
    return (await $`git ${args}`.cwd(cwd).quiet().text()).trim();
  }

  /** A branch off `from` with one commit writing `file`; returns its head. */
  async function branch(name: string, from: string, file: string, content: string): Promise<string> {
    await git("checkout", "--quiet", "-b", name, from);
    writeFileSync(join(cwd, file), content);
    await git("add", file);
    await git("commit", "--quiet", "-m", name);
    return git("rev-parse", "HEAD");
  }

  /** A fresh repo with one commit on `main`, writing base.txt; returns that commit. */
  async function init(): Promise<string> {
    cwd = mkdtempSync(join(tmpdir(), "merge-pr-stack-"));
    await git("init", "--quiet", "-b", "main");
    await git("config", "user.email", "test@example.com");
    await git("config", "user.name", "Test");
    await git("config", "commit.gpgsign", "false");
    writeFileSync(join(cwd, "base.txt"), "base\n");
    await git("add", "base.txt");
    await git("commit", "--quiet", "-m", "base");
    return git("rev-parse", "HEAD");
  }

  /** Commits `content` as `file` on the current branch; returns the commit. */
  async function commit(file: string, content: string, message: string): Promise<string> {
    writeFileSync(join(cwd, file), content);
    await git("add", file);
    await git("commit", "--quiet", "-m", message);
    return git("rev-parse", "HEAD");
  }

  const item = (pr: number, head: string) => ({ pr, title: `PR ${pr}`, headRefName: `pr${pr}`, head });

  test("stacks PRs in order, and leaves out one that conflicts with a PR ahead of it or adds nothing", async () => {
    const base = await init();
    const main = await branch("main-change", base, "main.txt", "main\n");

    const pr1 = await branch("pr1", base, "a.txt", "one\n");
    const pr2 = await branch("pr2", base, "a.txt", "two\n"); // conflicts with #1, not with main
    const pr3 = await branch("pr3", base, "b.txt", "three\n");
    const pr4 = await branch("pr4", base, "main.txt", "main\n"); // main already has its patch
    const pr5 = await branch("pr5", base, "b.txt", "three\n"); // #3, queued ahead, already did it

    await git("checkout", "--quiet", "--detach", main);
    const { stack, ejected } = await buildStack(cwd, main, [item(1, pr1), item(2, pr2), item(3, pr3), item(4, pr4), item(5, pr5)]);

    expect(stack.map((e) => e.pr)).toEqual([1, 3]);
    expect(ejected.map((e) => e.pr)).toEqual([2, 4, 5]);
    expect(ejected[0].reason).toContain("#1");
    expect(ejected[0].reason).toContain("a.txt");
    expect(ejected[1].reason).toContain("no commits of its own beyond main");
    expect(ejected[2].reason).toContain("no changes beyond main");

    // The checkout is the top of the stack, clean, with both PRs on main.
    expect(await git("rev-parse", "HEAD^{tree}")).toBe(stack[1].tree);
    expect(await git("status", "--porcelain")).toBe("");
    expect(readFileSync(join(cwd, "a.txt"), "utf8")).toBe("one\n");
    expect(readFileSync(join(cwd, "b.txt"), "utf8")).toBe("three\n");
    expect(readFileSync(join(cwd, "main.txt"), "utf8")).toBe("main\n");
    // Each entry's tree is main plus it and everything below it.
    await git("checkout", "--quiet", "--detach", main);
    await git("cherry-pick", ...stack[0].commits);
    expect(await git("rev-parse", "HEAD^{tree}")).toBe(stack[0].tree);
  }, GIT_TEST_TIMEOUT_MS);

  // A branch kept current by merging main holds its conflict resolutions in
  // the merge commits. Replayed commit by commit, without them, its later
  // commits conflict, although the branch contains main and merges cleanly.
  test("stacks a branch that merged main with a conflict resolution, as its net change", async () => {
    const base = await init();
    const main = await branch("main-change", base, "shared.txt", "main\n");
    const pr1 = await branch("pr1", base, "a.txt", "one\n");

    await branch("pr2", base, "shared.txt", "pr\n");
    expect((await $`git merge main-change`.cwd(cwd).quiet().nothrow()).exitCode).not.toBe(0);
    writeFileSync(join(cwd, "shared.txt"), "main and pr\n");
    await git("add", "shared.txt");
    await git("commit", "--quiet", "--no-edit");
    const pr2 = await commit("shared.txt", "main and pr\nmore\n", "builds on the resolution");

    await git("checkout", "--quiet", "--detach", main);
    const { stack, ejected } = await buildStack(cwd, main, [item(1, pr1), item(2, pr2)]);

    expect(ejected).toEqual([]);
    expect(stack.map((e) => e.pr)).toEqual([1, 2]);
    expect(stack[1].commits).toHaveLength(1);
    // The one commit is what GitHub titles the squash after.
    expect(await git("log", "-1", "--format=%B", stack[1].commits[0])).toBe("PR 2");
    expect(await git("rev-parse", "HEAD^{tree}")).toBe(stack[1].tree);
    expect(await git("status", "--porcelain")).toBe("");
    expect(readFileSync(join(cwd, "shared.txt"), "utf8")).toBe("main and pr\nmore\n");
    expect(readFileSync(join(cwd, "a.txt"), "utf8")).toBe("one\n");

    // Landing replays each entry's commits onto main as the PR below left it,
    // and must come out at the tree the gate tested.
    await git("checkout", "--quiet", "--detach", main);
    await git("cherry-pick", ...stack[0].commits);
    await git("cherry-pick", ...stack[1].commits);
    expect(await git("rev-parse", "HEAD^{tree}")).toBe(stack[1].tree);

    // Alone on main, the tested tree is the branch's own tree.
    await git("checkout", "--quiet", "--detach", main);
    const alone = await buildStack(cwd, main, [item(2, pr2)]);
    expect(alone.stack[0].tree).toBe(await git("rev-parse", `${pr2}^{tree}`));
  }, GIT_TEST_TIMEOUT_MS);

  // Nothing conflicts here, so the commits replay cleanly — without the fix-up
  // the author made while merging, onto a tree they never had.
  test("keeps a change made in a merge commit that merged main cleanly", async () => {
    const base = await init();
    const main = await branch("main-change", base, "name.txt", "new_name\n");

    await branch("pr1", base, "caller.txt", "call old_name\n");
    await git("merge", "--quiet", "--no-commit", "main-change");
    writeFileSync(join(cwd, "caller.txt"), "call new_name\n");
    await git("add", "caller.txt");
    await git("commit", "--quiet", "--no-edit");
    const pr1 = await commit("other.txt", "other\n", "a later commit");

    await git("checkout", "--quiet", "--detach", main);
    const { stack, ejected } = await buildStack(cwd, main, [item(1, pr1)]);

    expect(ejected).toEqual([]);
    expect(stack[0].tree).toBe(await git("rev-parse", `${pr1}^{tree}`));
    expect(readFileSync(join(cwd, "caller.txt"), "utf8")).toBe("call new_name\n");
    expect(await git("status", "--porcelain")).toBe("");
  }, GIT_TEST_TIMEOUT_MS);

  test("stacks a branch whose only change is in a merge commit", async () => {
    const base = await init();
    const main = await branch("main-change", base, "main.txt", "main\n");

    await git("checkout", "--quiet", "-b", "pr1", base);
    await git("merge", "--quiet", "--no-ff", "--no-commit", "main-change");
    writeFileSync(join(cwd, "fixup.txt"), "fixup\n");
    await git("add", "fixup.txt");
    await git("commit", "--quiet", "--no-edit");
    const pr1 = await git("rev-parse", "HEAD");

    await git("checkout", "--quiet", "--detach", main);
    const { stack, ejected } = await buildStack(cwd, main, [item(1, pr1)]);

    expect(ejected).toEqual([]);
    expect(stack[0].tree).toBe(await git("rev-parse", `${pr1}^{tree}`));
    expect(readFileSync(join(cwd, "fixup.txt"), "utf8")).toBe("fixup\n");
  }, GIT_TEST_TIMEOUT_MS);

  // A stacked branch whose first commit main already has by patch, after
  // which main edited the same lines: merging it conflicts, replaying it
  // skips the shared commit. A merge commit on the branch doesn't take that
  // away.
  test("falls back to the commits when a branch with a merge commit doesn't merge", async () => {
    const base = await init();
    await branch("pr1", base, "shared.txt", "one\n");
    const shared = await git("rev-parse", "HEAD");
    await branch("side", base, "side.txt", "side\n");
    // main gets the patch on a different parent, so as a different commit.
    await branch("main-change", base, "main.txt", "main\n");
    await git("cherry-pick", shared);
    const main = await commit("shared.txt", "one, edited\n", "main edits the same line");

    await git("checkout", "--quiet", "pr1");
    await git("merge", "--quiet", "--no-edit", "side");
    const pr1 = await commit("other.txt", "other\n", "the PR's own change");

    await git("checkout", "--quiet", "--detach", main);
    const { stack, ejected } = await buildStack(cwd, main, [item(1, pr1)]);

    expect(ejected).toEqual([]);
    expect(stack[0].commits.length).toBeGreaterThan(1);
    expect(readFileSync(join(cwd, "shared.txt"), "utf8")).toBe("one, edited\n");
    expect(readFileSync(join(cwd, "other.txt"), "utf8")).toBe("other\n");
    expect(await git("status", "--porcelain")).toBe("");
  }, GIT_TEST_TIMEOUT_MS);

  test("leaves out a branch that conflicts with main, naming the files, with the checkout back at main", async () => {
    const base = await init();
    const main = await branch("main-change", base, "shared.txt", "main\n");
    await branch("pr1", base, "shared.txt", "pr\n");
    const pr1 = await commit("other.txt", "other\n", "a second commit");

    await git("checkout", "--quiet", "--detach", main);
    const { stack, ejected } = await buildStack(cwd, main, [item(1, pr1)]);

    expect(stack).toEqual([]);
    expect(ejected.map((e) => e.pr)).toEqual([1]);
    expect(ejected[0].reason).toContain("it conflicts with main in: shared.txt.");
    expect(ejected[0].reason).toContain("Merge or rebase origin/main");
    expect(await git("rev-parse", "HEAD")).toBe(main);
    expect(await git("status", "--porcelain")).toBe("");
  }, GIT_TEST_TIMEOUT_MS);
});

describe("staleCheckoutRefusal", () => {
  const repos: string[] = [];
  afterEach(() => {
    for (const dir of repos.splice(0)) rmSync(dir, { recursive: true, force: true });
  });

  async function git(cwd: string, ...args: string[]): Promise<string> {
    return (await $`git ${args}`.cwd(cwd).quiet().text()).trim();
  }

  async function commit(cwd: string, file: string, message: string): Promise<void> {
    writeFileSync(join(cwd, file), `${message}\n`);
    await git(cwd, "add", file);
    await git(cwd, "commit", "--quiet", "-m", message);
  }

  /** A repo whose `origin/main` ref sits at the commit named `message`, with HEAD on a branch from the base. */
  async function repoWithOriginMain(): Promise<{ cwd: string; branch: () => Promise<void> }> {
    const cwd = mkdtempSync(join(tmpdir(), "merge-pr-stale-"));
    repos.push(cwd);
    await git(cwd, "init", "--quiet", "-b", "main");
    await git(cwd, "config", "user.email", "test@example.com");
    await git(cwd, "config", "user.name", "Test");
    await git(cwd, "config", "commit.gpgsign", "false");
    await commit(cwd, "base.txt", "base");
    await git(cwd, "update-ref", "refs/remotes/origin/main", "HEAD");
    return { cwd, branch: async () => void (await git(cwd, "checkout", "--quiet", "-b", "pr")) };
  }

  test("refuses a checkout cut before main moved, naming the fix", async () => {
    const { cwd, branch } = await repoWithOriginMain();
    await branch();
    await commit(cwd, "pr.txt", "pr change");
    await git(cwd, "checkout", "--quiet", "main");
    await commit(cwd, "main.txt", "main moved");
    await git(cwd, "update-ref", "refs/remotes/origin/main", "HEAD");
    await git(cwd, "checkout", "--quiet", "pr");

    const refusal = await staleCheckoutRefusal(cwd, false);
    expect(refusal).toContain("primary checkout");
    expect(refusal).toContain("git pull origin main");
  }, GIT_TEST_TIMEOUT_MS);

  test("passes at origin/main", async () => {
    const { cwd } = await repoWithOriginMain();
    expect(await staleCheckoutRefusal(cwd, false)).toBeNull();
  }, GIT_TEST_TIMEOUT_MS);

  test("passes a current branch whose own diff changes a merge script", async () => {
    const { cwd, branch } = await repoWithOriginMain();
    await branch();
    await commit(cwd, "merge-pr.ts", "change the merge script");
    expect(await staleCheckoutRefusal(cwd, false)).toBeNull();
  }, GIT_TEST_TIMEOUT_MS);
});
