// Covers how scripts/release.ts reports a failed pre-release `test:perf` run:
// the releaser is told which benchmarks failed, not just that the run did.
// Also covers release-notes generation: the "What's New" section must come
// from real data (GitHub's --generate-notes), never a hand-written summary
// that gets frozen at whatever it said the day it was written.
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, writeFileSync } from "fs";
import { tmpdir } from "os";
import path from "path";
import {
  buildReleaseCreateArgs,
  checkShapeRecord,
  recordReleaseShape,
  runReleaseSteps,
  shapeSnapshotPath,
  failingBenchmarks,
  generateReleaseNotes,
  prepareVersionBump
} from "./release";

describe("failingBenchmarks", () => {
  test("names each test from vitest's Failed Tests summary", () => {
    const output = [
      "   ✓ Suite > passing benchmark 12ms",
      "   × Suite > bulk ops complete in <100ms 212ms",
      "⎯⎯⎯⎯⎯⎯⎯ Failed Tests 2 ⎯⎯⎯⎯⎯⎯⎯",
      "",
      " FAIL  src/tests/performance/a.test.ts > Suite > bulk ops complete in <100ms",
      "AssertionError: expected 212 to be less than 100",
      " FAIL  src/tests/performance/b.test.ts > Other > render scales linearly",
      " Test Files  2 failed (2)"
    ].join("\n");

    expect(failingBenchmarks(output)).toEqual([
      "src/tests/performance/a.test.ts > Suite > bulk ops complete in <100ms",
      "src/tests/performance/b.test.ts > Other > render scales linearly"
    ]);
  });

  test("returns nothing when the output names no failing test", () => {
    // e.g. the run died before collecting tests; the caller still prints the tail.
    expect(failingBenchmarks("error: script not found\n")).toEqual([]);
  });
});

describe("generateReleaseNotes", () => {
  test("includes the given version and the downloads table, with no frozen changelog text", () => {
    const notes = generateReleaseNotes("v9.9.9");

    expect(notes).toContain("v9.9.9");
    expect(notes).toContain("NodeSpace_9.9.9_aarch64.dmg");

    // The old hand-written section was frozen at v0.1.4-alpha content and
    // shipped unchanged on every release that didn't pass --notes-file.
    expect(notes).not.toContain("v0.1.4-alpha");
    expect(notes).not.toContain("What's New");
    expect(notes).not.toContain("Table nodes");
    expect(notes).not.toContain("SurrealDB 3.x upgrade");
    expect(notes).not.toContain("Extension API");
  });
});

describe("buildReleaseCreateArgs", () => {
  test("delegates the change list to GitHub's own release-notes generation when no notes are given", () => {
    const args = buildReleaseCreateArgs({ version: "v1.2.3" });

    expect(args).toEqual(
      expect.arrayContaining(["gh", "release", "create", "v1.2.3", "--generate-notes"])
    );
    // The downloads table is still passed as --notes -- gh prepends it to
    // the notes it generates rather than replacing it.
    const notesIndex = args.indexOf("--notes");
    expect(notesIndex).toBeGreaterThan(-1);
    expect(args[notesIndex + 1]).toContain("v1.2.3");
  });

  test("keeps operator-supplied --notes as given", () => {
    const args = buildReleaseCreateArgs({ version: "v1.2.3", notes: "Custom release notes\n" });

    expect(args).not.toContain("--generate-notes");
    expect(args[args.indexOf("--notes") + 1]).toBe("Custom release notes\n");
  });

  test("passes through --draft and --prerelease", () => {
    const args = buildReleaseCreateArgs({
      version: "v1.2.3",
      draft: true,
      prerelease: true
    });

    expect(args).toContain("--draft");
    expect(args).toContain("--prerelease");
  });

  test("normalizes a version without a leading v", () => {
    const args = buildReleaseCreateArgs({ version: "1.2.3" });

    expect(args).toContain("v1.2.3");
  });
});

describe("buildReleaseCreateArgs target", () => {
  test("pins the tag to the bump commit when a target is given", () => {
    const args = buildReleaseCreateArgs({ version: "v1.2.3", target: "abc123" });
    expect(args.slice(args.indexOf("--target"), args.indexOf("--target") + 2)).toEqual([
      "--target",
      "abc123"
    ]);
  });

  test("omits --target when none is given", () => {
    expect(buildReleaseCreateArgs({ version: "v1.2.3" })).not.toContain("--target");
  });
});

describe("prepareVersionBump", () => {
  const SHA = "a".repeat(40);

  /** Fake runner: records commands; `fail` is a command prefix that exits non-zero. */
  function fake(opts: { dirty?: boolean; staged?: boolean; fail?: string; head?: string; remote?: string } = {}) {
    const calls: string[] = [];
    const run = (cmd: string[]) => {
      const line = cmd.join(" ");
      calls.push(line);
      const ok = (stdout = "") => ({ exitCode: 0, stdout, stderr: "" });
      if (opts.fail && line.startsWith(opts.fail)) {
        return { exitCode: 1, stdout: "", stderr: "boom" };
      }
      if (line === "git status --porcelain") return ok(opts.dirty === false ? "" : " M Cargo.toml\n");
      if (line === "git diff --cached --quiet") return { exitCode: opts.staged === false ? 0 : 1, stdout: "", stderr: "" };
      if (line === "git rev-parse HEAD") return ok((opts.head ?? SHA) + "\n");
      if (line === "git rev-parse FETCH_HEAD") return ok((opts.remote ?? SHA) + "\n");
      return ok();
    };
    return { calls, run };
  }

  test("commits, pushes, verifies and returns the pushed sha", () => {
    const { calls, run } = fake();
    expect(prepareVersionBump("1.2.3", run)).toBe(SHA);
    const commit = calls.findIndex((c) => c.startsWith("git commit"));
    const push = calls.indexOf("git push");
    expect(commit).toBeGreaterThan(-1);
    expect(push).toBeGreaterThan(commit);
    expect(calls.indexOf("git fetch origin main")).toBeGreaterThan(push);
  });

  for (const step of ["cargo check", "bun install", "git add", "git commit", "git push", "git fetch"]) {
    test(`aborts with a clear message when ${step} fails`, () => {
      const { calls, run } = fake({ fail: step });
      expect(() => prepareVersionBump("1.2.3", run)).toThrow(/No release or tag was created/);
      expect(() => prepareVersionBump("1.2.3", run)).toThrow(new RegExp(step));
      expect(calls.some((c) => c.startsWith("gh "))).toBe(false);
    });
  }

  test("aborts when HEAD is not origin/main after a push that reported success", () => {
    const { run } = fake({ remote: "b".repeat(40) });
    expect(() => prepareVersionBump("1.2.3", run)).toThrow(/not origin\/main/);
  });

  test("accepts a bump that is already committed and on origin/main", () => {
    const { calls, run } = fake({ dirty: false });
    expect(prepareVersionBump("1.2.3", run)).toBe(SHA);
    expect(calls.some((c) => c.startsWith("git commit") || c === "git push")).toBe(false);
  });

  test("skips the commit but still pushes when nothing is staged", () => {
    const { calls, run } = fake({ staged: false });
    expect(prepareVersionBump("1.2.3", run)).toBe(SHA);
    expect(calls.some((c) => c.startsWith("git commit"))).toBe(false);
    expect(calls).toContain("git push");
  });

  test("when behind origin/main, tells the releaser to use main, pull and merge the bump PR", () => {
    const { calls, run } = fake({ head: "c".repeat(40) });
    expect(() => prepareVersionBump("1.2.3", run)).toThrow(/switch to main.*git pull.*version-bump PR is merged/);
    expect(calls.some((c) => c.startsWith("gh "))).toBe(false);
  });

  test("rejects an already-committed bump that is not on origin/main", () => {
    const { run } = fake({ dirty: false, head: "c".repeat(40) });
    expect(() => prepareVersionBump("1.2.3", run)).toThrow(/not origin\/main/);
  });
});

describe("shape record at release", () => {
  const ok = { exitCode: 0, stdout: "", stderr: "" };

  function tree(snapshot?: string, current = '{"a":1}') {
    const root = mkdtempSync(path.join(tmpdir(), "release-shape-"));
    mkdirSync(path.join(root, "packages/core/shape-record/snapshots"), { recursive: true });
    writeFileSync(path.join(root, "packages/core/shape-record/current.json"), current);
    if (snapshot !== undefined) writeFileSync(path.join(root, shapeSnapshotPath("0.3.12")), snapshot);
    return root;
  }

  test("checkShapeRecord runs shape:check and passes when it does", () => {
    const calls: string[] = [];
    checkShapeRecord((cmd) => (calls.push(cmd.join(" ")), ok));
    expect(calls).toEqual(["bun run shape:check"]);
  });

  test("checkShapeRecord refuses when shape:check fails, naming the fix", () => {
    const run = () => ({ exitCode: 1, stdout: "", stderr: "" });
    expect(() => checkShapeRecord(run)).toThrow(/shape:check failed.*shape:gen.*change-log\.json.*No release or tag/s);
  });

  test("recordReleaseShape runs shape:release with the bare version and returns the snapshot to stage", () => {
    const calls: string[] = [];
    const staged = recordReleaseShape("v0.3.12", (cmd) => (calls.push(cmd.join(" ")), ok), tree());
    expect(calls).toEqual(["bun run shape:release 0.3.12"]);
    expect(staged).toBe("packages/core/shape-record/snapshots/0.3.12.json");
  });

  test("recordReleaseShape refuses when shape:release fails", () => {
    const run = () => ({ exitCode: 1, stdout: "", stderr: "" });
    expect(() => recordReleaseShape("0.3.12", run, tree())).toThrow(/shape:release failed.*No release or tag/s);
  });

  test("recordReleaseShape reuses a snapshot equal to current.json, so a rerun works", () => {
    const calls: string[] = [];
    const staged = recordReleaseShape("0.3.12", (cmd) => (calls.push(cmd.join(" ")), ok), tree('{"a":1}'));
    expect(calls).toEqual([]);
    expect(staged).toBe("packages/core/shape-record/snapshots/0.3.12.json");
  });

  test("recordReleaseShape leaves a differing existing snapshot to shape:release to refuse", () => {
    const calls: string[] = [];
    recordReleaseShape("0.3.12", (cmd) => (calls.push(cmd.join(" ")), ok), tree('{"a":2}'));
    expect(calls).toEqual(["bun run shape:release 0.3.12"]);
  });

  test("recordReleaseShape records nothing for a pre-release suffix", () => {
    const calls: string[] = [];
    expect(recordReleaseShape("0.4.0-rc1", (cmd) => (calls.push(cmd.join(" ")), ok), tree())).toBeNull();
    expect(calls).toEqual([]);
  });

  test("prepareVersionBump stages the snapshot with the version files, before the commit and push", () => {
    const { calls, run } = (() => {
      const calls: string[] = [];
      const run = (cmd: string[]) => {
        const line = cmd.join(" ");
        calls.push(line);
        const out = (stdout = "") => ({ exitCode: 0, stdout, stderr: "" });
        if (line === "git status --porcelain") return out(" M Cargo.toml\n");
        if (line === "git diff --cached --quiet") return { exitCode: 1, stdout: "", stderr: "" };
        if (line.startsWith("git rev-parse")) return out("a".repeat(40) + "\n");
        return out();
      };
      return { calls, run };
    })();
    prepareVersionBump("0.3.12", run, ["packages/core/shape-record/snapshots/0.3.12.json"]);
    const add = calls.indexOf("git add packages/core/shape-record/snapshots/0.3.12.json");
    expect(add).toBeGreaterThan(-1);
    expect(add).toBeLessThan(calls.findIndex((c) => c.startsWith("git commit")));
    expect(add).toBeLessThan(calls.indexOf("git push"));
  });
});

describe("runReleaseSteps order", () => {
  const STEPS = ["check", "perf", "record", "version", "bump", "create"];

  function steps(opts: { failAt?: string; perfOk?: boolean; snapshot?: string | null } = {}) {
    const calls: string[] = [];
    const step = (name: string) => {
      calls.push(name);
      if (opts.failAt === name) throw new Error(`${name} failed`);
    };
    return {
      calls,
      s: {
        checkShape: () => step("check"),
        perf: () => (step("perf"), opts.perfOk !== false),
        recordShape: () => (step("record"), opts.snapshot === undefined ? "snap.json" : opts.snapshot),
        updateVersion: () => step("version"),
        prepareBump: (_v: string, files: string[]) => (step("bump"), calls.push(`files:${files.join(",")}`), "sha"),
        createRelease: async () => step("create")
      }
    };
  }

  test("runs check, perf, record, version, bump, create in that order and targets the bump sha", async () => {
    const { calls, s } = steps();
    const config = { version: "0.3.12" } as { version: string; target?: string };
    expect(await runReleaseSteps(config, false, s)).toBe(true);
    expect(calls.filter((c) => !c.startsWith("files:"))).toEqual(STEPS);
    expect(calls).toContain("files:snap.json,packages/core/shape-record/releases.json");
    expect(config.target).toBe("sha");
  });

  test("--skip-perf omits only the benchmarks", async () => {
    const { calls, s } = steps();
    await runReleaseSteps({ version: "0.3.12" }, true, s);
    expect(calls.filter((c) => !c.startsWith("files:"))).toEqual(["check", "record", "version", "bump", "create"]);
  });

  test("passes no extra files when there is no snapshot", async () => {
    const { calls, s } = steps({ snapshot: null });
    await runReleaseSteps({ version: "0.4.0-rc1" }, true, s);
    expect(calls).toContain("files:");
  });

  for (let i = 0; i < 5; i++) {
    const name = ["check", "record", "version", "bump", "create"][i];
    test(`a failure at ${name} leaves every later step uncalled`, async () => {
      const { calls, s } = steps({ failAt: name });
      await expect(runReleaseSteps({ version: "0.3.12" }, false, s)).rejects.toThrow(`${name} failed`);
      const real = calls.filter((c) => !c.startsWith("files:"));
      expect(real).toEqual(STEPS.slice(0, STEPS.indexOf(name) + 1));
    });
  }

  test("a failing benchmark returns false and nothing after it runs", async () => {
    const { calls, s } = steps({ perfOk: false });
    expect(await runReleaseSteps({ version: "0.3.12" }, false, s)).toBe(false);
    expect(calls).toEqual(["check", "perf"]);
  });
});
