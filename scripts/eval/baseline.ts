/**
 * What a baseline of an eval suite is made of.
 *
 * A baseline is an `eval-run` node of kind `baseline` in the workspace graph
 * ([Eval results are graph records that gate a merge](nodespace://3c88fc64-76de-4e58-84fd-65c88583b7f5)),
 * written by `bun run eval <suite> --record-baseline` from three full reps
 * measured on `main`. This module condenses a results file into the lean
 * record that node carries: provenance, the per-scenario verdicts over the
 * reps, the failure reason of each scenario that did not pass every rep, and
 * how long the reps took. It carries no turn transcripts, which stay in the
 * run's own results file. `graph-results.ts` reads and writes the node.
 */

import { REPO_ROOT } from "./env.ts";
import type { EvalResults, Provenance, RunAggregate } from "./types.ts";

/** A baseline is three full reps; fewer would not tell a flaky scenario from a failing one. */
export const BASELINE_REPS = 3;

/** How long a run took, in milliseconds, per rep and in total. */
export interface RunTiming {
  totalMs: number;
  repMs: number[];
}

/** A scenario that did not pass every rep, with the first failure message recorded. */
export interface KnownFailure {
  id: string;
  passedReps: number;
  scoredReps: number;
  failure: string | null;
}

export interface Baseline {
  eval: string;
  label: string;
  provenance: Provenance;
  timing: RunTiming;
  aggregate: RunAggregate;
  /** Scenarios that fail on main, so a later run tells a known failure from a new one. */
  knownFailures: KnownFailure[];
}

/** Condense a full results file into the record a baseline or a pull request result carries. */
export function toBaseline(results: EvalResults): Baseline {
  const repMs = results.reps.map((r) => r.durationMs ?? 0);
  const knownFailures: KnownFailure[] = results.aggregate.scenarios
    .filter((s) => !s.setup && s.scoredReps > 0 && !s.passedAll)
    .map((s) => ({
      id: s.id,
      passedReps: s.passedReps,
      scoredReps: s.scoredReps,
      failure:
        results.reps
          .flatMap((r) => r.results)
          .find((r) => r.id === s.id && !r.passed && r.failure !== undefined)?.failure ?? null,
    }));
  return {
    eval: results.eval,
    label: results.label,
    provenance: results.provenance,
    timing: { totalMs: repMs.reduce((a, b) => a + b, 0), repMs },
    aggregate: results.aggregate,
    knownFailures,
  };
}

/** True when the working tree has uncommitted changes, so a commit would not say what was measured. */
export function treeIsDirty(): boolean {
  const r = Bun.spawnSync(["git", "-C", REPO_ROOT, "status", "--porcelain"], { stdout: "pipe", stderr: "pipe" });
  return r.exitCode === 0 && r.stdout.toString().trim().length > 0;
}

/** True when HEAD is `origin/main` or reachable from it. */
export function headIsOnMain(): boolean {
  return (
    Bun.spawnSync(["git", "-C", REPO_ROOT, "merge-base", "--is-ancestor", "HEAD", "origin/main"], {
      stdout: "pipe",
      stderr: "pipe",
    }).exitCode === 0
  );
}

/** Why `results` cannot become a baseline, or null. */
export function recordRefusal(results: EvalResults, onMain: boolean): string | null {
  if (results.selection !== undefined) return "a partial run (--only) is not a baseline";
  if (results.reps.length !== BASELINE_REPS) {
    return `a baseline is ${BASELINE_REPS} full reps; this run had ${results.reps.length}`;
  }
  if (results.reps.some((r) => r.provenance.dirty)) {
    return "the working tree was dirty during the run, so its commit does not say what was measured";
  }
  if (!onMain) return "HEAD is not on origin/main; a baseline is measured on main";
  return null;
}
