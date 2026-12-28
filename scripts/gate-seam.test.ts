// Covers the merge gate's Tauri-seam stage runner (scripts/gate-seam.ts):
// non-model seam tests run without holding the model lock, a stack reaching no
// local-agent suite skips the model-loading seam tests and never touches the
// model lock, and a stack reaching a local-agent suite runs only the
// model-loading seam tests under the model lock.
//
// Uses real lockfiles in a temp directory — like scripts/gate-lock.test.ts —
// so lock acquisition, queueing and release are verified against the real
// filesystem primitive.
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { REPO_ROOT } from "./eval/env";
import { ALL_SUITES } from "./eval/scope";
import {
  acquireGateLock,
  queueDir,
  readHolder,
  serializeHolder,
  type GateLock,
  type LockHolder,
} from "./gate-lock";
import {
  MODEL_SEAM_TEST_FILES,
  MODEL_SEAM_TESTS,
  modelSeamStage,
  nonModelSeamStage,
  runSeamStages,
  seamPlan,
} from "./gate-seam";
import type { StageSpec } from "./gate-stage";

const HOST = "test-host";

let dir: string;
let modelLockPath: string;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "gate-seam-test-"));
  modelLockPath = join(dir, "model.lock");
});

afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
});

function plantModelLock(overrides: Partial<LockHolder> = {}): LockHolder {
  const holder: LockHolder = {
    pid: 999_001,
    startedAt: 1000,
    host: HOST,
    user: "other-account",
    cwd: "/tmp/eval-worktree",
    kind: "eval decisions",
    ...overrides,
  };
  writeFileSync(modelLockPath, serializeHolder(holder));
  return holder;
}

describe("seamPlan", () => {
  test("skips model-loading seam tests when the stack reaches no local-agent suite", () => {
    const plan = seamPlan(["AGENTS.md", "packages/desktop-app/src/App.svelte", "packages/core/src/lib.rs"]);
    expect(plan.runModelTests).toBe(false);
    expect(plan.suites).toEqual([]);
  });

  test("runs model-loading seam tests when the stack reaches a local-agent suite", () => {
    const plan = seamPlan(["packages/agent/src/local_agent/routing.rs"]);
    expect(plan.runModelTests).toBe(true);
    expect(plan.suites).toEqual([...ALL_SUITES]);
  });

  test("runs model-loading seam tests when the stack changes an eval fixture", () => {
    const plan = seamPlan(["scripts/eval/fixtures/decisions.ts"]);
    expect(plan.runModelTests).toBe(true);
    expect(plan.suites).toEqual(["decisions"]);
  });

  test("skips model-loading seam tests for a change confined to the remote tools, which reach no suite", () => {
    for (const file of [
      "packages/agent/src/local_agent/cli_runner.rs",
      "packages/agent/src/local_agent/mcp_runner.rs",
      "packages/agent/src/local_agent/rest_runner.rs",
      "packages/agent/src/local_agent/tool_approval.rs",
    ]) {
      const plan = seamPlan([file]);
      expect(plan.runModelTests, file).toBe(false);
      expect(plan.suites, file).toEqual([]);
    }
  });

  test.each([
    "packages/agent/src/local_agent/remote_tools.rs",
    "packages/agent/src/local_agent/deletion_confirmation.rs",
    "packages/agent/src/local_agent/redaction.rs",
  ])("still runs model-loading seam tests for %s, which every turn runs", (file) => {
    const plan = seamPlan([file]);
    expect(plan.runModelTests).toBe(true);
    expect(plan.suites).toEqual([...ALL_SUITES]);
  });

  test.each([...MODEL_SEAM_TEST_FILES])(
    "runs model-loading seam tests when the stack edits %s",
    (file) => {
      const plan = seamPlan([file]);
      expect(plan.runModelTests).toBe(true);
      expect(plan.suites).toEqual([]);
    }
  );

  test("runs model-loading seam tests conservatively when the diff against base is unavailable", () => {
    const plan = seamPlan(null);
    expect(plan.runModelTests).toBe(true);
    expect(plan.suites).toEqual([]);
  });
});

describe("seam stage commands and Rust test names", () => {
  test("nonModelSeamStage skips every model-loading seam test and passes NODESPACED_TEST_BIN", () => {
    const stage = nonModelSeamStage("/tmp/nodespaced");
    expect(stage.env).toEqual({ NODESPACED_TEST_BIN: "/tmp/nodespaced" });
    expect(stage.command).toContain("cargo test -p nodespace-app-lib --test it -- --test-threads=1");
    for (const name of MODEL_SEAM_TESTS) {
      expect(stage.command).toContain(`--skip ${name}`);
    }
  });

  test("modelSeamStage runs only the model-loading seam tests, ignored ones included, with --exact", () => {
    const stage = modelSeamStage("/tmp/nodespaced");
    expect(stage.env).toEqual({ NODESPACED_TEST_BIN: "/tmp/nodespaced" });
    expect(stage.command).toContain("cargo test -p nodespace-app-lib --test it -- --test-threads=1 --ignored --exact");
    for (const name of MODEL_SEAM_TESTS) {
      expect(stage.command).toContain(name);
    }
  });

  test("every test in MODEL_SEAM_TESTS is #[ignore]d and every ignored seam test is in MODEL_SEAM_TESTS", () => {
    const itDir = join(REPO_ROOT, "packages/desktop-app/app-lib/tests/it");
    for (const fullName of MODEL_SEAM_TESTS) {
      const [mod, fn] = fullName.split("::");
      const source = readFileSync(join(itDir, `${mod}.rs`), "utf8");
      expect(source, `${fullName} must be #[ignore]d`).toMatch(
        new RegExp(`#\\[ignore[^\\]]*\\]\\s*async fn ${fn}\\b`)
      );
    }
    const listed = new Set<string>(MODEL_SEAM_TESTS);
    for (const file of readdirSync(itDir).filter((f) => f.endsWith(".rs") && f !== "main.rs")) {
      const mod = file.replace(/\.rs$/, "");
      const source = readFileSync(join(itDir, file), "utf8");
      for (const match of source.matchAll(/#\[ignore[^\]]*\]\s*async fn (\w+)/g)) {
        expect(listed.has(`${mod}::${match[1]}`), `${mod}::${match[1]} is ignored but in no gate lane`).toBe(true);
      }
    }
  });

  test("every test in MODEL_SEAM_TESTS exists in packages/desktop-app/app-lib/tests/it/", () => {
    const itDir = join(REPO_ROOT, "packages/desktop-app/app-lib/tests/it");
    for (const fullName of MODEL_SEAM_TESTS) {
      const [mod, fn] = fullName.split("::");
      const source = readFileSync(join(itDir, `${mod}.rs`), "utf8");
      expect(source, `${fullName} must exist in ${mod}.rs`).toMatch(new RegExp(`async fn ${fn}\\b`));
    }
  });

  test("every path in MODEL_SEAM_TEST_FILES exists in the repository", () => {
    for (const file of MODEL_SEAM_TEST_FILES) {
      expect(existsSync(join(REPO_ROOT, file)), `missing ${file}`).toBe(true);
    }
  });
});

describe("runSeamStages", () => {
  test("a stack reaching no agent suite runs the non-model seam tests and never takes the model lock", async () => {
    // Another process (e.g. a long-running eval) holds the real model lock.
    const evalHolder = plantModelLock();
    const ran: StageSpec[] = [];
    const logged: string[] = [];
    let acquireCalls = 0;

    const plan = await runSeamStages(
      { changedFiles: ["AGENTS.md", "packages/desktop-app/src/App.svelte"], daemonBinary: "/tmp/nodespaced" },
      {
        runStage: async (stage) => {
          ran.push(stage);
          // Even during the non-model seam tests, the eval's model lock is untouched.
          expect(readHolder(modelLockPath)).toEqual({ state: "held", holder: evalHolder });
        },
        acquireModelLock: async () => {
          acquireCalls += 1;
          throw new Error("must not touch the model lock when no agent suite is reached");
        },
        registerRelease: () => {
          throw new Error("must not register a model lock release when no lock was taken");
        },
        onModelLockBusy: () => {
          throw new Error("must not report model lock busy when no lock was requested");
        },
        log: (m) => logged.push(m),
      }
    );

    expect(plan.runModelTests).toBe(false);
    expect(acquireCalls).toBe(0);
    expect(ran.map((s) => s.label)).toEqual(["Tauri-seam integration tests (no model)"]);
    expect(existsSync(queueDir(modelLockPath))).toBe(false);
    expect(readHolder(modelLockPath)).toEqual({ state: "held", holder: evalHolder });
    expect(logged.join("\n")).toContain("model lock not taken");
  });

  test("a stack reaching an agent suite runs non-model tests unlocked, then holds the model lock ONLY for the model tests", async () => {
    const evalHolder = plantModelLock();
    const events: string[] = [];
    const lockSnapshots: Record<string, ReturnType<typeof readHolder>> = {};
    let polls = 0;
    let registered: GateLock | null = null;

    const plan = await runSeamStages(
      { changedFiles: ["packages/agent/src/seeds/skills/graph-editing.md"], daemonBinary: "/tmp/nodespaced" },
      {
        runStage: async (stage) => {
          events.push(`stage:${stage.label}`);
          lockSnapshots[stage.label] = readHolder(modelLockPath);
        },
        acquireModelLock: async () => {
          events.push("acquire:start");
          const lock = await acquireGateLock({
            lockPath: modelLockPath,
            host: HOST,
            kind: "merge gate seam model tests",
            urgent: true,
            pollIntervalMs: 0,
            isAlive: () => true,
            log: () => {},
            sleep: async () => {
              polls += 1;
              // Eval finishes on poll 2 and releases its lock.
              if (polls === 2) rmSync(modelLockPath, { force: true });
            },
          });
          events.push("acquire:done");
          return lock;
        },
        registerRelease: (lock) => {
          registered = lock;
        },
        onModelLockBusy: () => {
          throw new Error("model lock should have been acquired after eval finished");
        },
        log: () => {},
      }
    );

    expect(plan.runModelTests).toBe(true);
    expect(polls).toBe(2);
    expect(registered).not.toBeNull();
    expect(events).toEqual([
      "stage:Tauri-seam integration tests (no model)",
      "acquire:start",
      "acquire:done",
      "stage:Tauri-seam model-loading tests",
    ]);
    // Non-model seam tests ran while the eval still held the model lock — never waiting on it.
    expect(lockSnapshots["Tauri-seam integration tests (no model)"]).toEqual({ state: "held", holder: evalHolder });
    // Model-loading seam tests ran with this process holding the model lock.
    const duringModel = lockSnapshots["Tauri-seam model-loading tests"];
    expect(duringModel?.state).toBe("held");
    if (duringModel?.state === "held") expect(duringModel.holder.pid).toBe(process.pid);
    // Released as soon as the model-loading seam tests finished.
    expect(readHolder(modelLockPath)).toEqual({ state: "absent" });
  });

  test("releases the model lock when the model-loading seam stage throws", async () => {
    await expect(
      runSeamStages(
        { changedFiles: ["packages/agent/src/local_agent/agent_loop.rs"], daemonBinary: "/tmp/nodespaced" },
        {
          runStage: async (stage) => {
            if (stage.label === "Tauri-seam model-loading tests") {
              expect(readHolder(modelLockPath).state).toBe("held");
              throw new Error("inference failed");
            }
          },
          acquireModelLock: () =>
            acquireGateLock({
              lockPath: modelLockPath,
              host: HOST,
              pollIntervalMs: 0,
              sleep: async () => {},
              log: () => {},
            }),
          registerRelease: () => {},
          onModelLockBusy: () => {},
          log: () => {},
        }
      )
    ).rejects.toThrow("inference failed");

    expect(readHolder(modelLockPath)).toEqual({ state: "absent" });
  });

  test("reports busy and skips model tests when the model lock wait expires", async () => {
    const evalHolder = plantModelLock();
    const ran: string[] = [];
    const busyHolders: (LockHolder | null)[] = [];
    let clock = 0;

    await runSeamStages(
      { changedFiles: ["scripts/eval/fixtures/routing.ts"], daemonBinary: "/tmp/nodespaced" },
      {
        runStage: async (stage) => {
          ran.push(stage.label);
        },
        acquireModelLock: () =>
          acquireGateLock({
            lockPath: modelLockPath,
            host: HOST,
            isAlive: () => true,
            maxWaitMs: 10,
            pollIntervalMs: 0,
            now: () => clock,
            sleep: async () => {
              clock += 20;
            },
            log: () => {},
            quietTimeout: true,
          }),
        registerRelease: () => {
          throw new Error("must not register release for an unheld lock");
        },
        onModelLockBusy: (lock) => {
          busyHolders.push(lock.lastHolder);
        },
        log: () => {},
      }
    );

    expect(ran).toEqual(["Tauri-seam integration tests (no model)"]);
    expect(busyHolders).toEqual([evalHolder]);
    expect(readHolder(modelLockPath)).toEqual({ state: "held", holder: evalHolder });
  });
});

describe("wiring in test-gate.ts and eval-run.ts", () => {
  test("test-gate.ts delegates the seam tests and model lock to runSeamStages", () => {
    const gate = readFileSync(join(import.meta.dir, "test-gate.ts"), "utf8");
    expect(gate).toContain('from "./gate-seam"');
    expect(gate).toContain("await runSeamStages(");
    // MODEL_LOCK_PATH appears only inside the acquireModelLock callback handed to runSeamStages.
    expect(gate.match(/MODEL_LOCK_PATH/g)?.length).toBe(2); // import + acquireModelLock
  });

  test("gate-seam.ts and eval-run.ts both read the single changed-path map in scripts/eval/scope.ts", () => {
    const seam = readFileSync(join(import.meta.dir, "gate-seam.ts"), "utf8");
    const evalRun = readFileSync(join(import.meta.dir, "eval-run.ts"), "utf8");
    expect(seam).toContain('from "./eval/scope.ts"');
    expect(evalRun).toContain('from "./eval/scope.ts"');
    expect(seam).toContain("suitesForPaths(");
    expect(evalRun).toContain("suitesForPaths(");
  });
});
