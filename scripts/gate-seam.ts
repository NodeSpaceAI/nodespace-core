#!/usr/bin/env bun
/**
 * The merge gate's Tauri-seam stages (`scripts/test-gate.ts`).
 *
 * Most seam tests in `packages/desktop-app/app-lib/tests/it/` are sub-second
 * and need no chat model; only `MODEL_SEAM_TESTS` load a real GGUF chat model
 * onto the GPU. Keeping them apart lets the non-model seam tests always run
 * without holding the model lock, and lets a stack that reaches no local-agent
 * suite skip the model-loading tests and never take the model lock at all.
 *
 * Which paths reach the local agent comes from the single shared changed-path
 * map in `scripts/eval/scope.ts`, the same map `bun run eval` reads
 * ([Eval results are graph records that gate a merge](nodespace://3c88fc64-76de-4e58-84fd-65c88583b7f5)).
 */

import { suitesForPaths, type EvalSuite } from "./eval/scope.ts";
import type { GateLock } from "./gate-lock.ts";
import type { StageSpec } from "./gate-stage.ts";

const MINUTE = 60_000;

/**
 * Exact test names in `nodespace-app-lib --test it` that load a real GGUF chat
 * model onto the GPU (`LlamaChatInferenceEngine`).
 *
 * Every one is `#[ignore]`d in its source, so a default `cargo test` lists it
 * as skipped and only the model stage (which passes `--ignored`) runs it. All
 * four need the model file and stay behind the model lock:
 * - `ai_chat_send_reaches_idle_with_no_stuck_processing_state` drives
 *   `EnsureModelReady` and runs real inference.
 * - `load_then_unload_reaches_a_clean_terminal_state` drives `chat_model_load`,
 *   which eagerly loads the full GGUF engine in `local_agent_service.rs`.
 * - `download_of_an_already_present_model_reaches_ready_with_no_error` and
 *   `chat_model_list_still_succeeds_after_a_download` need the downloaded file
 *   linked into the daemon.
 */
export const MODEL_SEAM_TESTS = [
  "ai_chat_send_to_idle_test::ai_chat_send_reaches_idle_with_no_stuck_processing_state",
  "model_download_terminal_state_test::download_of_an_already_present_model_reaches_ready_with_no_error",
  "model_download_terminal_state_test::chat_model_list_still_succeeds_after_a_download",
  "model_download_terminal_state_test::load_then_unload_reaches_a_clean_terminal_state",
] as const;

/**
 * Seam test files, Tauri command handlers, and the seam stage runner itself
 * whose own edits must still run `MODEL_SEAM_TESTS` even when no local-agent
 * eval suite path changed.
 */
export const MODEL_SEAM_TEST_FILES: readonly string[] = [
  "packages/desktop-app/app-lib/tests/it/ai_chat_send_to_idle_test.rs",
  "packages/desktop-app/app-lib/tests/it/model_download_terminal_state_test.rs",
  "packages/desktop-app/app-lib/src/commands/chat_models.rs",
  "scripts/gate-seam.ts",
];

export interface SeamPlan {
  /** Whether `MODEL_SEAM_TESTS` run (under the model lock). */
  runModelTests: boolean;
  /** The local-agent eval suites the stack reaches, from `scripts/eval/scope.ts`. */
  suites: EvalSuite[];
  /** Human-readable explanation for the gate log. */
  reason: string;
}

/**
 * Decides whether the stack needs the model-loading seam tests. Pure, for
 * testing. A null diff (missing `--base` or unreadable git history) fails safe
 * and runs them.
 */
export function seamPlan(changedFiles: readonly string[] | null): SeamPlan {
  if (changedFiles === null) {
    return {
      runModelTests: true,
      suites: [],
      reason: "stack diff against base unavailable — running model-loading seam tests conservatively",
    };
  }
  const suites = suitesForPaths(changedFiles);
  if (suites.length > 0) {
    return {
      runModelTests: true,
      suites,
      reason: `stack reaches local-agent eval suites (${suites.join(", ")})`,
    };
  }
  const touched = changedFiles.filter((file) => MODEL_SEAM_TEST_FILES.includes(file));
  if (touched.length > 0) {
    return {
      runModelTests: true,
      suites: [],
      reason: `stack changes model-loading seam test or command (${touched.join(", ")})`,
    };
  }
  return {
    runModelTests: false,
    suites: [],
    reason: "stack reaches no local-agent suite",
  };
}

/**
 * The Tauri-seam stage that needs no chat model: every test in `tests/it/`
 * except `MODEL_SEAM_TESTS`, run with `--test-threads=1` so daemon spawns do
 * not contend with each other.
 */
export function nonModelSeamStage(daemonBinary: string): StageSpec {
  const skips = MODEL_SEAM_TESTS.map((name) => `--skip ${name}`).join(" ");
  return {
    label: "Tauri-seam integration tests (no model)",
    command: `cargo test -p nodespace-app-lib --test it -- --test-threads=1 ${skips}`,
    timeoutMs: 15 * MINUTE,
    env: { NODESPACED_TEST_BIN: daemonBinary },
  };
}

/**
 * The Tauri-seam stage that loads a real chat model: only `MODEL_SEAM_TESTS`,
 * run under the model lock. They are `#[ignore]`d, so the command passes
 * `--ignored`: without it cargo runs none of them and reports ok. On a machine
 * without the model they fail with PREREQUISITE MISSING.
 */
export function modelSeamStage(daemonBinary: string): StageSpec {
  const filters = MODEL_SEAM_TESTS.join(" ");
  return {
    label: "Tauri-seam model-loading tests",
    command: `cargo test -p nodespace-app-lib --test it -- --test-threads=1 --ignored --exact ${filters}`,
    timeoutMs: 15 * MINUTE,
    env: { NODESPACED_TEST_BIN: daemonBinary },
  };
}

export interface SeamRunDeps {
  runStage: (stage: StageSpec) => Promise<void>;
  acquireModelLock: () => Promise<GateLock>;
  registerRelease: (lock: GateLock) => void;
  onModelLockBusy: (lock: GateLock) => void | Promise<void>;
  log: (message: string) => void;
}

/**
 * Runs the Tauri-seam stages for a merge gate:
 * 1. Always runs every non-model seam test without holding the model lock.
 * 2. When `seamPlan` says no model-loading test is needed, skips them and
 *    never acquires the model lock.
 * 3. Otherwise acquires the model lock only for `modelSeamStage` and releases
 *    it immediately after that stage finishes.
 */
export async function runSeamStages(
  opts: { changedFiles: readonly string[] | null; daemonBinary: string },
  deps: SeamRunDeps
): Promise<SeamPlan> {
  const plan = seamPlan(opts.changedFiles);
  await deps.runStage(nonModelSeamStage(opts.daemonBinary));

  if (!plan.runModelTests) {
    deps.log(`  – skipping Tauri-seam model-loading tests (${plan.reason}); model lock not taken.`);
    return plan;
  }

  const modelSlot = await deps.acquireModelLock();
  if (!modelSlot.held) {
    await deps.onModelLockBusy(modelSlot);
    return plan;
  }
  deps.registerRelease(modelSlot);
  try {
    await deps.runStage(modelSeamStage(opts.daemonBinary));
  } finally {
    modelSlot.release();
  }
  return plan;
}
