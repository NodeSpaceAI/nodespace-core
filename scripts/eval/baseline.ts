/**
 * The committed baseline of an eval suite.
 *
 * Each suite has one file, `scripts/eval/baselines/<suite>.json`, produced on
 * `main` by `bun run eval <suite> --record-baseline` (three full reps). A later
 * run of the suite compares itself with that file unless `--baseline` names
 * another. The file is lean: provenance, the per-scenario verdicts over the
 * reps, the failure reason of each scenario that did not pass every rep, and
 * how long the reps took. It carries no turn transcripts, which stay in the
 * run's own results file.
 */

import { join } from "node:path";
import { REPO_ROOT } from "./env.ts";
import type { EvalResults, Provenance, RunAggregate } from "./types.ts";

export const BASELINES_DIR = join(REPO_ROOT, "scripts", "eval", "baselines");

/** A baseline is three full reps; fewer would not tell a flaky scenario from a failing one. */
export const BASELINE_REPS = 3;

/** Where the committed baseline of the suite named `evalName` lives. */
export function baselinePathFor(evalName: string, dir: string = BASELINES_DIR): string {
  return join(dir, `${evalName}.json`);
}

/** The baseline a run was compared against, as its commit and when it was recorded. */
export interface ComparedAgainst {
  /** Full commit the compared baseline was measured at. */
  evalCommit: string;
  recordedAt: string;
}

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
  /** The main baseline this one was compared against, or null when there was none. */
  comparedAgainst: ComparedAgainst | null;
  aggregate: RunAggregate;
  /** Scenarios that fail on main, so a later run tells a known failure from a new one. */
  knownFailures: KnownFailure[];
}

/** The commit and time of a parsed baseline file, or null when it carries neither. */
export function identityOf(parsed: unknown): ComparedAgainst | null {
  if (typeof parsed !== "object" || parsed === null) return null;
  const p = (parsed as { provenance?: Partial<Provenance> }).provenance;
  if (typeof p?.evalCommit !== "string" || typeof p.recordedAt !== "string") return null;
  return { evalCommit: p.evalCommit, recordedAt: p.recordedAt };
}

/** Condense a full results file into the committed baseline of its suite. */
export function toBaseline(results: EvalResults, comparedAgainst: ComparedAgainst | null): Baseline {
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
    comparedAgainst,
    aggregate: results.aggregate,
    knownFailures,
  };
}

/** Why `results` cannot become a committed baseline, or null. */
export function recordRefusal(
  results: EvalResults,
  onMain: boolean,
): string | null {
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
