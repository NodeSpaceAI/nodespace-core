/**
 * Unit tests for the baseline helpers: what a recorded baseline carries, what
 * refuses a recording, and that a run reads a baseline back as the suite's
 * verdicts. No daemon, no model.
 */

import { describe, expect, test } from "bun:test";
import { BASELINE_REPS, recordRefusal, toBaseline } from "./baseline.ts";
import { aggregateReps, readBaselineReliability } from "./runner.ts";
import type { EvalResults, Provenance, RepResult, ScenarioResult } from "./types.ts";

const COMMIT = "0123456789abcdef0123456789abcdef01234567";

const provenance = (over: Partial<Provenance> = {}): Provenance => ({
  model: "gemma-4-e4b-q4km",
  recordedAt: "2026-12-12T20:00:00.000Z",
  hostMemoryGb: 17.2,
  nCtx: 32768,
  evalCommit: COMMIT,
  dirty: false,
  guidance: { skill: [] },
  ...over,
});

const scenario = (id: string, passed: boolean, failure?: string): ScenarioResult => ({
  id,
  scenario: `scenario ${id}`,
  prompt: "p",
  passed,
  ...(failure === undefined ? {} : { failure }),
  turns: [],
});

const rep = (n: number, results: ScenarioResult[], durationMs = 60_000): RepResult => ({
  rep: n,
  provenance: provenance(),
  durationMs,
  summary: {
    total: results.length,
    passed: results.filter((r) => r.passed).length,
    failed: results.filter((r) => !r.passed).length,
  } as RepResult["summary"],
  results,
});

function run(reps: RepResult[], over: Partial<EvalResults> = {}): EvalResults {
  return {
    eval: "routing",
    label: "main",
    provenance: provenance(),
    aggregate: aggregateReps(reps.map((r) => r.results)),
    reps,
    ...over,
  };
}

const threeReps = () => [
  rep(1, [scenario("a", true), scenario("b", false, "wrong skill")]),
  rep(2, [scenario("a", true), scenario("b", false, "wrong skill again")]),
  rep(3, [scenario("a", true), scenario("b", false, "wrong skill")], 120_000),
];

describe("toBaseline", () => {
  test("keeps the full commit and the timing", () => {
    const b = toBaseline(run(threeReps()));
    expect(b.provenance.evalCommit).toBe(COMMIT);
    expect(b.timing).toEqual({ totalMs: 240_000, repMs: [60_000, 60_000, 120_000] });
  });

  test("records a scenario that fails on main as a known failure with its reason", () => {
    expect(toBaseline(run(threeReps())).knownFailures).toEqual([
      { id: "b", passedReps: 0, scoredReps: 3, failure: "wrong skill" },
    ]);
  });

  test("carries no turn transcripts", () => {
    expect(JSON.stringify(toBaseline(run(threeReps())))).not.toContain('"turns"');
  });
});

describe("a recorded baseline read back by a run", () => {
  test("gives the same per-scenario verdicts as the run it came from", () => {
    const b = toBaseline(run(threeReps()));
    const base = readBaselineReliability(JSON.parse(JSON.stringify(b)));
    expect(base?.reps).toBe(3);
    expect(base?.byId.get("a")?.passedAll).toBe(true);
    expect(base?.byId.get("b")?.passedAll).toBe(false);
  });
});

describe("recordRefusal", () => {
  test("accepts three full clean reps on main", () => {
    expect(recordRefusal(run(threeReps()), true)).toBeNull();
  });

  test("refuses a partial run, the wrong rep count and a branch off main, and not a dirty tree", () => {
    expect(recordRefusal(run(threeReps(), { selection: ["a"] }), true)).toContain("partial");
    expect(recordRefusal(run(threeReps().slice(0, 1)), true)).toContain(`${BASELINE_REPS} full reps`);
    const dirty = threeReps();
    dirty[1].provenance = provenance({ dirty: true });
    expect(recordRefusal(run(dirty), true)).toBeNull();
    expect(recordRefusal(run(threeReps()), false)).toContain("origin/main");
  });
});
