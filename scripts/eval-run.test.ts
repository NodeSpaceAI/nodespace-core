// Covers `bun run eval` (scripts/eval-run.ts) with no daemon and no model: the
// argument rules, the model and disk refusals, the order of lock, daemon and
// cleanup, and the queue behind another holder of the machine slot.
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { hostname, tmpdir } from "node:os";
import { join } from "node:path";
import {
  EMBEDDING_FILE,
  EVAL_RUNS,
  ABORT_NOTE,
  isolationRefusal,
  machineSlotRefusal,
  waitForMachineSlot,
  MODEL_FILES,
  modelRefusal,
  modelStatusRefusal,
  parseArgs,
  preflightRefusals,
  prepareRun,
  purgeHome,
  recordFinishedRun,
  reapStale,
  runEvalCommand,
  servedDbPath,
  suiteCommand,
  type EvalArgs,
  type Plan,
  type RecordIo,
  type RunDeps,
} from "./eval-run";
import type { RunRecord } from "./eval/graph-results";
import type { EvalResults } from "./eval/types";
import { acquireGateLock, MODEL_HOLD_CAP_MS, MODEL_WAIT_CAP_MS, type GateLock, type LockRead } from "./gate-lock";
import { MIN_FREE_GIB } from "./gate-disk";

const MODEL = "gemma-4-e4b-q4km";

describe("parseArgs --on-top-of", () => {
  test("takes a pull request number", () => {
    expect((parseArgs(["routing", "--on-top-of", "4571"]) as EvalArgs).onTopOf).toBe(4571);
  });
  test("refuses a value that is not a pull request number", () => {
    expect(parseArgs(["routing", "--on-top-of", "abc"])).toContain("takes a pull request number");
  });
  test("refuses a partial run, a named baseline file and a baseline record", () => {
    for (const other of [["--only", "a"], ["--baseline", "x.json"], ["--record-baseline"]]) {
      expect(parseArgs(["routing", "--on-top-of", "9", ...other])).toContain("--on-top-of needs a full run");
    }
  });
});

describe("parseArgs", () => {
  test("takes a suite, a label and a selection", () => {
    const a = parseArgs(["routing", "mine", "--only", "a,b"]) as EvalArgs;
    expect(a).toMatchObject({ suite: "routing", label: "mine", only: "a,b" });
  });

  test("refuses an unknown suite, a fixed flag and --only with --baseline", () => {
    expect(parseArgs(["nope"])).toContain('unknown suite "nope"');
    expect(parseArgs(["routing", "--runs", "5"])).toContain("fixed by this command");
    expect(parseArgs(["routing", "--only", "a", "--runs", "5"])).toContain("fixed by this command");
    expect(parseArgs(["routing", "--only", "a", "--baseline", "b.json"])).toContain("not comparable");
  });

  test("--record-baseline takes a full run only", () => {
    expect(parseArgs(["routing", "--record-baseline"])).toMatchObject({ suite: "routing", recordBaseline: true });
    expect(parseArgs(["routing", "--record-baseline", "--only", "a"])).toContain("drop --only and --baseline");
    expect(parseArgs(["routing", "--record-baseline", "--baseline", "b.json"])).toContain("drop --only and --baseline");
  });

  test("--suites prints reached suites without taking a suite name, and accepts --base", () => {
    expect(parseArgs(["--suites"])).toEqual({ listSuites: true });
    expect(parseArgs(["--suites", "--base", "origin/main"])).toEqual({ listSuites: true, base: "origin/main" });
    expect(parseArgs(["--suites", "--base"])).toContain("missing its value");
    expect(parseArgs(["--suites", "routing"])).toContain("--suites takes no suite name");
  });
});

describe("modelRefusal", () => {
  const has = (...files: string[]) => (p: string) => files.some((f) => p.endsWith(f));

  test("names the download command when the chat model is absent, and does not download", () => {
    const msg = modelRefusal(MODEL, "/m", has(EMBEDDING_FILE))!;
    expect(msg).toContain(MODEL_FILES[MODEL].file);
    expect(msg).toContain(`nodespace model load ${MODEL}`);
    expect(msg).toContain("live daemon");
    expect(msg).toContain("never downloads");
  });

  test("names the embedding download when that model is absent", () => {
    expect(modelRefusal(MODEL, "/m", has(MODEL_FILES[MODEL].file), () => MODEL_FILES[MODEL].bytes)).toContain("bun run download:models");
  });

  test("refuses a chat model file of the wrong size as corrupt, without redownloading it", () => {
    const msg = modelRefusal(MODEL, "/m", has(MODEL_FILES[MODEL].file, EMBEDDING_FILE), () => 12)!;
    expect(msg).toContain("partial or corrupt");
    expect(msg).toContain("never downloads");
  });

  test("passes when both files are present, and for a remote model", () => {
    const right = () => MODEL_FILES[MODEL].bytes;
    expect(modelRefusal(MODEL, "/m", has(MODEL_FILES[MODEL].file, EMBEDDING_FILE), right)).toBeNull();
    expect(modelRefusal("openai-compat:x:y", "/m", () => false)).toBeNull();
  });
});

describe("preflightRefusals", () => {
  const base = { model: MODEL, modelsDir: "/m", binaries: { daemon: "/d", cli: "/c" }, exists: () => true, sizeOf: () => MODEL_FILES[MODEL].bytes };

  test("refuses when free disk is below the merge gate's limit", () => {
    const out = preflightRefusals({ ...base, free: MIN_FREE_GIB - 1 });
    expect(out).toHaveLength(1);
    expect(out[0]).toContain(`needs at least ${MIN_FREE_GIB}`);
  });

  test("passes with room, the models and the binaries", () => {
    expect(preflightRefusals({ ...base, free: MIN_FREE_GIB + 5 })).toEqual([]);
  });

  test("refuses a missing binary with the build command", () => {
    const out = preflightRefusals({ ...base, free: 100, exists: (p) => p !== "/d" });
    expect(out[0]).toContain("cargo build --release");
  });
});

describe("waitForMachineSlot", () => {
  test("waits while the slot is held, prints the holder, and returns when it frees", async () => {
    let polls = 0;
    const lines: string[] = [];
    let t = 0;
    const out = await waitForMachineSlot({
      check: () => (++polls < 3 ? "The machine slot is held by pid 42" : null),
      sleep: async (ms) => { t += ms; },
      now: () => t,
      log: (l) => lines.push(l),
    });
    expect(out).toBeNull();
    expect(polls).toBe(3);
    expect(lines.join("\n")).toContain("pid 42");
  });

  test("gives up with a refusal after the cap", async () => {
    let t = 0;
    const out = await waitForMachineSlot({
      check: () => "The machine slot is held by pid 42",
      sleep: async (ms) => { t += ms; },
      now: () => t,
      log: () => {},
      capMs: 60_000,
      pollMs: 10_000,
    });
    expect(out).toContain("Gave up waiting");
  });
});

describe("machineSlotRefusal", () => {
  const held = (pid: number): LockRead =>
    ({ state: "held", holder: { pid, host: hostname(), user: "u", cwd: "/x", startedAt: 0 } }) as unknown as LockRead;

  test("refuses while a live process holds the machine slot", () => {
    expect(machineSlotRefusal(() => held(42), () => true)).toContain("pid 42");
  });

  test("passes when the slot is absent or its holder is dead", () => {
    expect(machineSlotRefusal(() => ({ state: "absent" }))).toBeNull();
    expect(machineSlotRefusal(() => held(42), () => false)).toBeNull();
  });
});

describe("modelStatusRefusal", () => {
  const list = (status: string) => JSON.stringify({ models: [{ id: MODEL, status: { status } }] });

  test("passes a ready or loaded model", () => {
    expect(modelStatusRefusal(list("ready"), MODEL)).toBeNull();
    expect(modelStatusRefusal(list("loaded"), MODEL)).toBeNull();
  });

  test("refuses any other status and names the live-daemon fix", () => {
    const msg = modelStatusRefusal(list("not_downloaded"), MODEL)!;
    expect(msg).toContain("not_downloaded");
    expect(msg).toContain(`nodespace model load ${MODEL}`);
    expect(modelStatusRefusal("garbage", MODEL)).toContain("unknown");
  });
});

describe("reapStale", () => {
  test("removes the scratch home an earlier run recorded and the record itself", () => {
    const base = mkdtempSync(join(tmpdir(), "eval-reap-"));
    const active = join(base, "active");
    const home = "/tmp/ns-eval-reaptest";
    mkdirSync(home, { recursive: true });
    writeFileSync(active, home);
    try {
      reapStale(active);
      expect(existsSync(home)).toBe(false);
      expect(existsSync(active)).toBe(false);
    } finally {
      rmSync(home, { recursive: true, force: true });
      rmSync(base, { recursive: true, force: true });
    }
  });

  test("leaves a recorded path outside the eval scratch prefix alone", () => {
    const base = mkdtempSync(join(tmpdir(), "eval-reap-"));
    const active = join(base, "active");
    writeFileSync(active, base);
    reapStale(active);
    expect(existsSync(base)).toBe(true);
    rmSync(base, { recursive: true, force: true });
  });
});

describe("hold limits", () => {
  test("the gate waits for the model lock longer than an eval may hold it", () => {
    expect(MODEL_WAIT_CAP_MS).toBeGreaterThan(MODEL_HOLD_CAP_MS);
  });
});

describe("isolation", () => {
  test("reads the last served_db_path and refuses one outside the home", () => {
    const log = "served_db_path=/Users/x/.nodespace/database/nodespace.db\nserved_db_path=/tmp/ns-eval-1/database/nodespace.db";
    expect(servedDbPath(log)).toBe("/tmp/ns-eval-1/database/nodespace.db");
    expect(isolationRefusal(servedDbPath(log), "/tmp/ns-eval-1")).toBeNull();
    expect(isolationRefusal("/Users/x/.nodespace/database/nodespace.db", "/tmp/ns-eval-1")).toContain("outside");
    expect(isolationRefusal(null, "/tmp/ns-eval-1")).toContain("never logged");
  });

  test("a purge keeps the log and pid file and removes the rest", () => {
    const d = mkdtempSync(join(tmpdir(), "eval-purge-"));
    try {
      for (const f of ["daemon.log", "daemon.pid", "databases.toml"]) writeFileSync(join(d, f), "x");
      purgeHome(d);
      expect(readdirSync(d).sort()).toEqual(["daemon.log", "daemon.pid"]);
    } finally {
      rmSync(d, { recursive: true, force: true });
    }
  });
});

describe("suiteCommand", () => {
  test("runs three reps with the restart hook, and passes a selection through", () => {
    const plan: Plan = { args: { suite: "agent", label: "l", only: "a" }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" };
    const cmd = suiteCommand(plan, "/tmp/h");
    expect(cmd.join(" ")).toContain("agent-matrix.ts l");
    expect(cmd[cmd.indexOf("--runs") + 1]).toBe(String(EVAL_RUNS));
    expect(cmd[cmd.indexOf("--between-runs") + 1]).toContain("--restart /tmp/h");
    expect(cmd.slice(cmd.indexOf("--only"), cmd.indexOf("--only") + 2)).toEqual(["--only", "a"]);
  });

  test("hands the suite the baseline file read from the graph, unless one is named", () => {
    const plan: Plan = { args: { suite: "routing", label: "l" }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" };
    expect(suiteCommand(plan, "/tmp/h", "/tmp/b.json").slice(-2)).toEqual(["--baseline", "/tmp/b.json"]);
    const named: Plan = { ...plan, args: { ...plan.args, baseline: "mine.json" } };
    expect(suiteCommand(named, "/tmp/h", "/tmp/b.json").slice(-2)).toEqual(["--baseline", "mine.json"]);
    expect(suiteCommand(plan, "/tmp/h")).not.toContain("--baseline");
  });

  test("a partial run may be one rep, and a single rep has no restart hook", () => {
    expect(parseArgs(["routing", "--only", "a", "--runs", "1"])).toMatchObject({ only: "a", runs: 1 });
    expect(parseArgs(["routing", "--runs", "1"])).toContain("only together with --only");
    const one: Plan = { args: { suite: "routing", label: "l", only: "a", runs: 1 }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" };
    const cmd = suiteCommand(one, "/tmp/h");
    expect(cmd[cmd.indexOf("--runs") + 1]).toBe("1");
    expect(cmd).not.toContain("--between-runs");
    const full: Plan = { ...one, args: { suite: "routing", label: "l" } };
    expect(suiteCommand(full, "/tmp/h")).toContain("--between-runs");
  });

  test("asks the suite to stop rep 1 at an unexpected failure, naming the known failures", () => {
    const plan: Plan = { args: { suite: "routing", label: "l" }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" };
    const cmd = suiteCommand(plan, "/tmp/h", undefined, ["a", "b"]);
    expect(cmd).toContain("--fail-fast");
    expect(cmd[cmd.indexOf("--known-failures") + 1]).toBe("a,b");
    expect(suiteCommand(plan, "/tmp/h")).not.toContain("--known-failures");
    const baseline: Plan = { ...plan, args: { ...plan.args, recordBaseline: true } };
    expect(suiteCommand(baseline, "/tmp/h", undefined, ["a"])).not.toContain("--fail-fast");
  });

  test("never passes --record-baseline to the suite, which records nothing", () => {
    const plan: Plan = { args: { suite: "routing", label: "l", recordBaseline: true }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" };
    expect(suiteCommand(plan, "/tmp/h")).not.toContain("--record-baseline");
  });
});

describe("runEvalCommand", () => {
  const plan: Plan = { args: { suite: "routing", label: "l" }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" };
  let events: string[];

  function deps(over: Partial<RunDeps> = {}): RunDeps {
    return {
      refusals: () => [],
      waitForMachine: async () => null,
      machineHeld: () => null,
      reapStale: () => events.push("reap"),
      acquire: async () => {
        events.push("acquire");
        return { held: true, lastHolder: null, release: () => events.push("release") };
      },
      makeHome: () => "/tmp/h",
      start: () => {
        events.push("start");
        return { home: "/tmp/h", socket: "/tmp/h/s", log: "/tmp/h/l" };
      },
      stop: () => events.push("stop"),
      cleanHome: () => events.push("clean"),
      prepare: () => {
        events.push("prepare");
        return { baselinePath: null, baseline: null, knownFailures: [] };
      },
      runSuite: async () => {
        events.push("run");
        return 0;
      },
      record: () => {
        events.push("record");
        return null;
      },
      log: () => {},
      ...over,
    };
  }

  beforeEach(() => {
    events = [];
  });

  test("takes the slot before the daemon and releases both after the suite", async () => {
    expect(await runEvalCommand(plan, deps())).toBe(0);
    expect(events).toEqual(["acquire", "reap", "prepare", "start", "run", "record", "stop", "clean", "release"]);
  });

  test("a refusal starts nothing and takes no slot", async () => {
    expect(await runEvalCommand(plan, deps({ refusals: () => ["no"] }))).toBe(2);
    expect(events).toEqual([]);
  });

  test("a machine slot that stays held past the wait starts nothing and takes no model lock", async () => {
    expect(await runEvalCommand(plan, deps({ waitForMachine: async () => "machine busy" }))).toBe(2);
    expect(events).toEqual([]);
  });

  test("a machine slot taken during the model-lock wait refuses before the daemon starts", async () => {
    const code = await runEvalCommand(plan, deps({ machineHeld: () => "machine busy" }));
    expect(code).toBe(2);
    expect(events).toEqual(["acquire", "release"]);
  });

  test("a model lock that stays busy refuses instead of running", async () => {
    const code = await runEvalCommand(plan, deps({ acquire: async () => ({ held: false, lastHolder: null, release: () => events.push("release") }) }));
    expect(code).toBe(2);
    expect(events).toEqual([]);
  });

  test("an aborted run says a retry reruns all three reps from a fresh home", async () => {
    const lines: string[] = [];
    await runEvalCommand(plan, deps({ runSuite: async () => 2, log: (l) => lines.push(l) }));
    expect(lines).toContain(ABORT_NOTE);
    expect(ABORT_NOTE).toContain("all three reps");
    expect(ABORT_NOTE).toContain("fresh scratch home");
  });

  test("stops the daemon and releases the slot when the suite throws", async () => {
    const code = await runEvalCommand(plan, deps({ runSuite: async () => { throw new Error("boom"); } }));
    expect(code).toBe(2);
    expect(events).toEqual(["acquire", "reap", "prepare", "start", "stop", "clean", "release"]);
  });

  test("stops the daemon when the daemon fails to start", async () => {
    await runEvalCommand(plan, deps({ start: () => { throw new Error("no socket"); } }));
    expect(events).toEqual(["acquire", "reap", "prepare", "stop", "clean", "release"]);
  });

  test("returns the suite's exit code, and records a run that failed scenarios", async () => {
    expect(await runEvalCommand(plan, deps({ runSuite: async () => 1 }))).toBe(1);
    expect(events).toContain("record");
  });

  test("records nothing for an aborted run", async () => {
    await runEvalCommand(plan, deps({ runSuite: async () => 2 }));
    expect(events).not.toContain("record");
  });

  test("a workspace that cannot be read refuses before the daemon starts", async () => {
    const code = await runEvalCommand(plan, deps({ prepare: () => { throw new Error("no eval-run type"); } }));
    expect(code).toBe(2);
    expect(events).not.toContain("start");
  });

  test("a run that cannot be recorded exits 2 and names its results file", async () => {
    const lines: string[] = [];
    const withOut: Plan = { ...plan, args: { ...plan.args, out: "/tmp/r.json" } };
    const code = await runEvalCommand(withOut, deps({ record: () => { throw new Error("daemon down"); }, log: (l) => lines.push(l) }));
    expect(code).toBe(2);
    expect(lines.join("")).toContain("daemon down");
    expect(lines.join("")).toContain("/tmp/r.json");
  });
});

describe("the machine slot queue", () => {
  let dir: string;
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "eval-slot-"));
  });
  afterEach(() => rmSync(dir, { recursive: true, force: true }));

  test("an eval waits behind the holder, prints who holds it, then runs", async () => {
    const lockPath = join(dir, "machine.lock");
    const holder = await acquireGateLock({ lockPath, what: "merge gate", pid: 111, isAlive: () => true, sleep: async () => {} });
    expect(holder.held).toBe(true);

    const lines: string[] = [];
    let waits = 0;
    const waiter: GateLock = await acquireGateLock({
      lockPath,
      what: "agent eval run",
      pid: 222,
      isAlive: () => true,
      log: (m) => lines.push(m),
      sleep: async () => {
        if (++waits === 2) holder.release();
      },
    });
    expect(waiter.held).toBe(true);
    expect(lines.join("\n")).toContain("111");
    waiter.release();
  });
});

describe("prepareRun", () => {
  const plan = (args: Partial<EvalArgs> = {}): Plan => ({ args: { suite: "routing", label: "l", out: "/tmp/r.json", ...args }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" });
  const node = { id: "base", properties: { runs: 3, scenarios: "[]" } };
  const aheadNode = { id: "ahead-result", properties: { runs: 3, scenarios: '[{"id":"z"}]', known_failures: "[]" } };
  const io = (over: Partial<Parameters<typeof prepareRun>[1]> = {}) => {
    const written: Record<string, string> = {};
    return { written, deps: { read: () => node, readOnTopOf: () => aheadNode, write: (p: string, b: string) => { written[p] = b; }, onMain: () => true, ...over } };
  };

  test("writes the current baseline beside the results file", () => {
    const { written, deps } = io();
    expect(prepareRun(plan(), deps)).toEqual({ baselinePath: "/tmp/r.json.baseline.json", baseline: node, knownFailures: [] });
    expect(JSON.parse(written["/tmp/r.json.baseline.json"])).toEqual({ aggregate: { reps: 3, scenarios: [] } });
  });

  test("--on-top-of compares with the named pull request's result and records it as the baseline compared against", () => {
    const { written, deps } = io();
    const prepared = prepareRun(plan({ onTopOf: 4571 }), deps);
    expect(prepared.baseline).toBe(aheadNode);
    expect(JSON.parse(written["/tmp/r.json.baseline.json"])).toEqual({ aggregate: { reps: 3, scenarios: [{ id: "z" }] } });
  });

  test("--on-top-of with no result for that pull request stops the run", () => {
    const { deps } = io({ readOnTopOf: () => { throw new Error("pull request #7 has no routing eval result"); } });
    expect(() => prepareRun(plan({ onTopOf: 7 }), deps)).toThrow("no routing eval result");
  });

  test("compares with nothing when the suite has no baseline yet", () => {
    expect(prepareRun(plan(), io({ read: () => null }).deps)).toEqual({ baselinePath: null, baseline: null, knownFailures: [] });
  });

  test("a partial run and a run against a named file compare with nothing", () => {
    const { written, deps } = io();
    expect(prepareRun(plan({ only: "a" }), deps)).toMatchObject({ baselinePath: null, baseline: null, knownFailures: [] });
    expect(prepareRun(plan({ baseline: "x.json" }), deps)).toMatchObject({ baselinePath: null, baseline: null, knownFailures: [] });
    expect(written).toEqual({});
  });

  test("every run reads the baseline's known failures, a partial one included", () => {
    const withKnown = { id: "base", properties: { runs: 3, scenarios: "[]", known_failures: JSON.stringify([{ id: "x" }, { id: "y" }]) } };
    const deps = io({ read: () => withKnown }).deps;
    expect(prepareRun(plan(), deps).knownFailures).toEqual(["x", "y"]);
    expect(prepareRun(plan({ only: "a" }), deps).knownFailures).toEqual(["x", "y"]);
    expect(prepareRun(plan({ baseline: "x.json" }), deps).knownFailures).toEqual(["x", "y"]);
  });

  test("a baseline refuses a HEAD off main before any run, and needs no clean tree", () => {
    expect(() => prepareRun(plan({ recordBaseline: true }), io({ onMain: () => false }).deps)).toThrow("origin/main");
    expect(() => prepareRun(plan({ recordBaseline: true }), io().deps)).not.toThrow();
  });

  test("a run that is not a baseline needs HEAD nowhere in particular", () => {
    expect(() => prepareRun(plan(), io({ onMain: () => false }).deps)).not.toThrow();
  });
});

describe("recordFinishedRun", () => {
  const SHA = "a".repeat(40);
  const plan = (args: Partial<EvalArgs> = {}): Plan => ({ args: { suite: "routing", label: "l", ...args }, model: MODEL, modelsDir: "/m", daemonBin: "/d", cliBin: "/c" });
  const prov = (dirty = false) => ({ model: MODEL, recordedAt: "t", hostMemoryGb: 1, nCtx: 1, evalCommit: SHA, dirty, guidance: {} });
  const results = (dirty = false, reps = 3) =>
    ({ eval: "routing", label: "l", provenance: prov(dirty), aggregate: {}, reps: Array.from({ length: reps }, () => ({ provenance: prov(dirty) })) }) as unknown as EvalResults;
  const base = { id: "base", properties: {} };
  const io = (recorded: RunRecord[], over: Partial<RecordIo> = {}): RecordIo => ({
    onMain: () => true,
    commit: (sha) => ({ title: sha.slice(0, 7), url: `https://x/commit/${sha}` }),
    issueId: () => "issue",
    pullRequest: () => ({ title: "pr", url: "https://x/pull/1" }),
    record: (run) => (recorded.push(run), "new"),
    ...over,
  });

  test("a branch's result links its issue, its pull request and the baseline it was compared with", () => {
    const recorded: RunRecord[] = [];
    recordFinishedRun(plan(), { baselinePath: "b", baseline: base, knownFailures: [] }, results(), io(recorded));
    expect(recorded[0]).toMatchObject({ kind: "pull_request_result", issueId: "issue", comparedAgainst: "base", supersedes: null, pullRequest: { url: "https://x/pull/1" } });
    expect(recorded[0].commit.url).toBe(`https://x/commit/${SHA}`);
  });

  test("a baseline supersedes the previous one and links no issue or pull request", () => {
    const recorded: RunRecord[] = [];
    recordFinishedRun(plan({ recordBaseline: true }), { baselinePath: "b", baseline: base, knownFailures: [] }, results(), io(recorded));
    expect(recorded[0]).toMatchObject({ kind: "baseline", issueId: null, pullRequest: null, comparedAgainst: null, supersedes: "base" });
  });

  test("a baseline needs three reps on main and no clean tree", () => {
    const recorded: RunRecord[] = [];
    expect(() => recordFinishedRun(plan({ recordBaseline: true }), { baselinePath: null, baseline: null, knownFailures: [] }, results(true), io(recorded))).not.toThrow();
    recorded.length = 0;
    expect(() => recordFinishedRun(plan({ recordBaseline: true }), { baselinePath: null, baseline: null, knownFailures: [] }, results(false), io(recorded, { onMain: () => false }))).toThrow("origin/main");
    expect(recorded).toEqual([]);
  });

  test("a partial run or a run against a named file is recorded nowhere", () => {
    const recorded: RunRecord[] = [];
    expect(recordFinishedRun(plan({ only: "a" }), { baselinePath: null, baseline: null, knownFailures: [] }, results(), io(recorded))).toBeNull();
    expect(recordFinishedRun(plan({ baseline: "x" }), { baselinePath: null, baseline: null, knownFailures: [] }, results(), io(recorded))).toBeNull();
    expect(recorded).toEqual([]);
  });
});
