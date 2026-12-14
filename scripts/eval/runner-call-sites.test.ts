/**
 * The four places `runRep` marks a group's setup as failed.
 *
 * `withSetupFailure` is tested in isolation in runner.test.ts; these run
 * `runRep` itself, so deleting a call site (a setup turn that never reached the
 * model, came back empty, never had its tool offered, or failed its own
 * assertion) makes a test here fail. Every turn goes through a stand-in for
 * `aichat.ts`, a script that answers from a table, so no daemon and no model is
 * involved: the runner is the thing under test, and the daemon's output is the
 * only input it reads.
 */

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runRep, stopRuleFor, UnexpectedFailure } from "./runner.ts";
import type { EvalEnv } from "./env.ts";
import { EnvironmentError } from "./preflight.ts";
import type { EvalFixture, Scenario, ScenarioResult } from "./types.ts";

let dir: string;
let aichat: string;

/** Answers `new` with a chat id and `send <chat> <message>` from the table in STUB_TURNS. */
const STUB = `
if (process.argv[2] === "new") { console.log("chat-1"); process.exit(0); }
const table = JSON.parse(process.env.STUB_TURNS ?? "{}");
const out = table[process.argv[4]];
if (out === undefined) { console.error("no stub for: " + process.argv[4]); process.exit(1); }
if (out === "FAIL") { console.error("daemon unreachable"); process.exit(1); }
console.log(out);
`;

beforeAll(() => {
  dir = mkdtempSync(join(tmpdir(), "runner-call-sites-"));
  aichat = join(dir, "aichat-stub.ts");
  writeFileSync(aichat, STUB);
});

afterAll(() => rmSync(dir, { recursive: true, force: true }));

const env = (): EvalEnv => ({
  nsBin: "/nonexistent/nodespace",
  socket: "/nonexistent.sock",
  log: "/nonexistent.log",
  model: "stub",
  timeoutMs: 1000,
  aichat,
});

const SETUP: Scenario = { id: "11a", scenario: "setup", prompt: "set it up", setup: true };
const NEXT: Scenario = { id: "11b", scenario: "depends on setup", prompt: "use it" };

const GOOD = "[tools offered] create_node\n[tool] create_node\nassistant> done";

function fixture(opts: { setupPasses: boolean }): EvalFixture {
  return {
    name: "call-sites",
    description: "runRep call sites",
    groups: [[SETUP, NEXT]],
    score: (scenario) =>
      scenario.id === "11a" && !opts.setupPasses
        ? { passed: false, failure: "the setup assertion failed" }
        : { passed: true },
    requiredTools: (scenario) => (scenario.id === "11a" ? ["create_node"] : []),
  };
}

function run(
  setupTurn: string,
  opts: { setupPasses?: boolean } = {},
): { setup: ScenarioResult; next: ScenarioResult } {
  process.env.STUB_TURNS = JSON.stringify({
    [SETUP.prompt]: setupTurn,
    [NEXT.prompt]: GOOD,
  });
  const results = runRep(fixture({ setupPasses: opts.setupPasses ?? true }), env());
  expect(results.map((r) => r.id)).toEqual(["11a", "11b"]);
  return { setup: results[0]!, next: results[1]! };
}

describe("runRep: a setup turn that established nothing excludes the scenarios after it", () => {
  test("control: a setup turn that passes leaves the next scenario scored", () => {
    const { setup, next } = run(GOOD);
    expect(setup.passed).toBe(true);
    expect(next.excludedAsSetupFailed).toBeUndefined();
    expect(next.passed).toBe(true);
  });

  test("a setup turn that never reached the model", () => {
    const { setup, next } = run("FAIL");
    expect(setup.excludedAsSendFailed).toBe(true);
    expect(next.excludedAsSetupFailed).toBe(true);
    expect(next.passed).toBe(false);
  });

  test("a setup turn with an empty generation", () => {
    const { setup, next } = run("[tools offered] create_node\n[empty-generation]\nassistant> ");
    expect(setup.excludedAsEmptyGeneration).toBe(true);
    expect(next.excludedAsSetupFailed).toBe(true);
  });

  test("a setup turn whose asserted tool was never offered", () => {
    const { setup, next } = run("[tools offered] search_nodes\nassistant> looked");
    expect(setup.excludedAsToolNotOffered).toBe(true);
    expect(next.excludedAsSetupFailed).toBe(true);
  });

  test("a setup turn that fails its own assertion", () => {
    const { setup, next } = run(GOOD, { setupPasses: false });
    expect(setup.passed).toBe(false);
    expect(setup.excludedAsSetup).toBe(true);
    expect(next.excludedAsSetupFailed).toBe(true);
  });
});

describe("runRep: a group's first turn waits for what its seed returned", () => {
  /**
   * A `nodespace` stand-in that answers `database list` with `db`, the database
   * the embedding wait reads. Exits 1 for anything else.
   */
  function nsStub(db: string | null): string {
    const bin = join(dir, `ns-stub-${Math.random().toString(36).slice(2)}`);
    const list = db === null ? "" : JSON.stringify({ databases: [{ path: db, is_default: true }] });
    writeFileSync(
      bin,
      `#!/bin/sh\ncase "$*" in *"database list"*) ${db === null ? "exit 1" : `echo '${list}'`} ;; *) exit 1 ;; esac\n`,
    );
    chmodSync(bin, 0o755);
    return bin;
  }

  function seeded(ids: string[]): EvalFixture {
    return {
      name: "seed-wait",
      description: "runRep seed wait",
      groups: [[NEXT]],
      seedGroup: () => ids,
      score: () => ({ passed: true }),
    };
  }

  test("an embedded seed lets the turn run", () => {
    const db = join(dir, "embedded.db");
    const sql =
      "CREATE TABLE embedding (node_id TEXT, stale INTEGER);" +
      "INSERT INTO embedding VALUES ('n1',0);";
    expect(Bun.spawnSync(["sqlite3", db, sql]).exitCode).toBe(0);
    process.env.STUB_TURNS = JSON.stringify({ [NEXT.prompt]: GOOD });
    const results = runRep(seeded(["n1"]), { ...env(), nsBin: nsStub(db) });
    expect(results.map((r) => r.passed)).toEqual([true]);
  });

  test("a seed whose embeddings cannot be checked stops the rep before its turn", () => {
    // An empty turn table: a turn that ran would come back as a send failure,
    // not as this throw.
    process.env.STUB_TURNS = "{}";
    expect(() => runRep(seeded(["n1"]), { ...env(), nsBin: nsStub(null) })).toThrow(
      EnvironmentError,
    );
  });
});

describe("runRep: rep 1 stops at the first unexpected failure", () => {
  const A: Scenario = { id: "ff-a", scenario: "first", prompt: "first prompt" };
  const B: Scenario = { id: "ff-b", scenario: "second", prompt: "second prompt" };
  const C: Scenario = { id: "ff-c", scenario: "third", prompt: "third prompt" };

  /** Scenarios whose id is in `failing` fail their assertion; the rest pass. */
  const failing = (ids: string[]): EvalFixture => ({
    name: "fail-fast",
    description: "runRep stop rule",
    groups: [[A, B, C]],
    score: (scenario) =>
      ids.includes(scenario.id) ? { passed: false, failure: `${scenario.id} answered wrong` } : { passed: true },
  });

  const turns = () => {
    process.env.STUB_TURNS = JSON.stringify({ [A.prompt]: GOOD, [B.prompt]: GOOD, [C.prompt]: GOOD });
  };

  test("a scenario outside the known failures ends the rep where it failed", () => {
    turns();
    let thrown: unknown;
    try {
      runRep(failing(["ff-b"]), env(), stopRuleFor(1, true, []));
    } catch (e) {
      thrown = e;
    }
    expect(thrown).toBeInstanceOf(UnexpectedFailure);
    expect(thrown).toMatchObject({ scenarioId: "ff-b", why: "ff-b answered wrong" });
  });

  test("the scenarios after the failure are not run", () => {
    turns();
    // C has no stub entry: reaching it would fail the send, not stop at B.
    process.env.STUB_TURNS = JSON.stringify({ [A.prompt]: GOOD, [B.prompt]: GOOD });
    expect(() => runRep(failing(["ff-b"]), env(), stopRuleFor(1, true, []))).toThrow(UnexpectedFailure);
  });

  test("a known failure does not stop the rep", () => {
    turns();
    const results = runRep(failing(["ff-b"]), env(), stopRuleFor(1, true, ["ff-b"]));
    expect(results.map((r) => [r.id, r.passed])).toEqual([
      ["ff-a", true],
      ["ff-b", false],
      ["ff-c", true],
    ]);
  });

  test("a failure in rep 2 or rep 3 does not stop the rep", () => {
    turns();
    for (const rep of [2, 3]) {
      const results = runRep(failing(["ff-b"]), env(), stopRuleFor(rep, true, []));
      expect(results).toHaveLength(3);
    }
  });

  test("without --fail-fast nothing stops the rep", () => {
    turns();
    expect(runRep(failing(["ff-a", "ff-b"]), env(), stopRuleFor(1, false, []))).toHaveLength(3);
  });

  test("a turn that never reached the model is the environment, not an unexpected failure", () => {
    process.env.STUB_TURNS = JSON.stringify({ [A.prompt]: "FAIL", [B.prompt]: GOOD, [C.prompt]: GOOD });
    // One failed send is excluded from the score, so the rep carries on.
    expect(runRep(failing([]), env(), stopRuleFor(1, true, []))).toHaveLength(3);
  });
});
