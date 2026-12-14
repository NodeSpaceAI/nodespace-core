/**
 * Maps changed repository paths to the local-agent eval suites they reach.
 *
 * One map serves both `bun run eval` (`scripts/eval-run.ts`) and the merge
 * gate (`scripts/gate-seam.ts` via `scripts/test-gate.ts`), so the eval
 * command and the gate agree on which changes reach the local agent
 * ([Eval results are graph records that gate a merge](nodespace://3c88fc64-76de-4e58-84fd-65c88583b7f5)).
 *
 * Paths outside the local agent (frontend, core storage, external ACP/PTY
 * agents, prose and tooling scripts) reach no
 * suite, so the merge gate skips the model-loading seam tests and never takes
 * the model lock for them.
 */

import { spawnSync } from "node:child_process";
import { REPO_ROOT } from "./env.ts";

/** Every local-agent eval suite, in canonical display order. */
export const ALL_SUITES = ["routing", "agent", "decisions", "grounding", "tasks"] as const;

export type EvalSuite = (typeof ALL_SUITES)[number];

export interface EvalPathRule {
  /** Directory prefix (ending in `/`) or exact repository-relative file path. */
  path: string;
  /** The eval suites a change at `path` can affect. */
  suites: readonly EvalSuite[];
}

/**
 * Changed-path map from repository paths to the eval suites they reach:
 * local-agent guidance, built-in skills and prompt assembly, local-agent
 * runtime code in `packages/agent`, `packages/daemon` and
 * `packages/nlp-engine`, and each eval fixture.
 *
 * Excluded on purpose:
 * - `packages/agent/src/acp/`, `pty/`, `agent_catalog/`, `spawned.rs` and
 *   `golden/` do not run in the local-agent chat turn path.
 * - `scripts/eval/fixtures/*.test.ts` are unit tests of the fixture scoring
 *   functions, not the scenarios themselves.
 */
export const EVAL_PATH_RULES: readonly EvalPathRule[] = [
  // Local-agent guidance, built-in skills, rules and prompt assembly
  { path: "packages/agent/src/seeds/guidance/", suites: ALL_SUITES },
  { path: "packages/agent/src/seeds/skills/", suites: ALL_SUITES },
  { path: "packages/agent/src/seeds/rules/agent/", suites: ALL_SUITES },
  { path: "packages/agent/src/agent_guidance.rs", suites: ALL_SUITES },
  { path: "packages/agent/src/prompt_assembler.rs", suites: ALL_SUITES },
  { path: "packages/agent/src/skill_pipeline.rs", suites: ALL_SUITES },
  { path: "packages/agent/src/skill_rules.rs", suites: ALL_SUITES },

  // The shipped SKILL.md and the seeds it is generated from. Its text is what
  // an agent that runs the eval is told about NodeSpace, so a change to it
  // moves every suite.
  { path: "packages/skill/SKILL.md", suites: ALL_SUITES },
  { path: "packages/agent/src/seeds/skill-md/", suites: ALL_SUITES },
  { path: "packages/agent/src/seeds/rules/skill-md/", suites: ALL_SUITES },

  // Local-agent runtime, daemon turn wiring and inference engine
  { path: "packages/agent/src/agent_types.rs", suites: ALL_SUITES },
  { path: "packages/agent/src/local_agent/", suites: ALL_SUITES },
  { path: "packages/daemon/src/services/local_agent_service.rs", suites: ALL_SUITES },
  { path: "packages/daemon/src/services/chat_messages.rs", suites: ALL_SUITES },
  { path: "packages/daemon/src/services/chat_pins.rs", suites: ALL_SUITES },
  { path: "packages/daemon/src/services/chat_idle_gate.rs", suites: ALL_SUITES },
  { path: "packages/nlp-engine/", suites: ALL_SUITES },

  // Eval fixtures (each reaches its own suite; seed-helpers feeds grounding and tasks)
  { path: "scripts/eval/fixtures/routing.ts", suites: ["routing"] },
  { path: "scripts/eval/fixtures/agent-matrix.ts", suites: ["agent"] },
  { path: "scripts/eval/fixtures/decisions.ts", suites: ["decisions"] },
  { path: "scripts/eval/fixtures/grounding.ts", suites: ["grounding"] },
  { path: "scripts/eval/fixtures/tasks.ts", suites: ["tasks"] },
  { path: "scripts/eval/fixtures/seed-helpers.ts", suites: ["grounding", "tasks"] },
];

/** The repository paths whose change reaches `suite`: the pathspecs of its rules. */
export function pathsForSuite(suite: EvalSuite): string[] {
  return EVAL_PATH_RULES.filter((rule) => rule.suites.includes(suite)).map((rule) => rule.path);
}

function matchesRule(file: string, rule: EvalPathRule): boolean {
  return rule.path.endsWith("/") ? file.startsWith(rule.path) : file === rule.path;
}

/**
 * The eval suites `files` reach, deduplicated and in `ALL_SUITES` order.
 * Pure, for testing and shared by `eval-run.ts` and `gate-seam.ts`.
 */
export function suitesForPaths(files: readonly string[]): EvalSuite[] {
  const hit = new Set<EvalSuite>();
  for (const raw of files) {
    const file = raw.trim();
    if (file === "") continue;
    for (const rule of EVAL_PATH_RULES) {
      if (matchesRule(file, rule)) {
        for (const suite of rule.suites) hit.add(suite);
      }
    }
  }
  return ALL_SUITES.filter((suite) => hit.has(suite));
}

/** True when `files` reach at least one local-agent eval suite. */
export function reachesLocalAgent(files: readonly string[]): boolean {
  return suitesForPaths(files).length > 0;
}

function gitLines(args: string[], cwd: string): string[] {
  const result = spawnSync("git", ["-C", cwd, ...args], { encoding: "utf8" });
  if (result.status !== 0) {
    const why = (result.stderr || result.stdout || "").trim() || `git ${args[0]} exited ${result.status}`;
    throw new Error(why);
  }
  return (result.stdout ?? "")
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "");
}

/**
 * Files changed on the current branch relative to the merge-base with
 * `baseRef` (defaulting to `origin/main`), including uncommitted and untracked
 * files. Uses `--no-renames` so both sides of a rename are checked.
 */
export function changedBranchFiles(baseRef: string = "origin/main", cwd: string = REPO_ROOT): string[] {
  const base = gitLines(["merge-base", baseRef, "HEAD"], cwd)[0];
  if (!base) throw new Error(`could not determine merge-base with ${baseRef}`);
  const committed = gitLines(["diff", "--name-only", "--no-renames", base, "HEAD"], cwd);
  const uncommitted = gitLines(["diff", "--name-only", "--no-renames", "HEAD"], cwd);
  const untracked = gitLines(["ls-files", "--others", "--exclude-standard"], cwd);
  return [...new Set([...committed, ...uncommitted, ...untracked])];
}
