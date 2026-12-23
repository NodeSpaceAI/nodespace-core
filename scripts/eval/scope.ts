/**
 * Maps changed repository paths to the local-agent eval suites they reach.
 *
 * One map serves both `bun run eval` (`scripts/eval-run.ts`) and the merge
 * gate (`scripts/gate-seam.ts` via `scripts/test-gate.ts`), so the eval
 * command and the gate agree on which changes reach the local agent
 * ([Eval results are graph records that gate a merge](nodespace://3c88fc64-76de-4e58-84fd-65c88583b7f5)).
 *
 * The map is built from what each suite declares it exercises
 * (`SUITE_DECLARATIONS`: its fixture files and the built-in tools its scenarios
 * name), from the paths every suite shares (`SHARED_PATHS`: guidance, the
 * prompt and the local-agent runtime) and from the paths that implement one
 * tool (`TOOL_PATHS`). A change to a shared path reaches every suite; a change
 * to a suite's fixture reaches the suites that declare that file; a change
 * confined to one tool reaches only the suites that declare the tool. When
 * several paths match a file the most specific one decides, so a tool's own
 * file inside a shared directory reaches the tool's suites and not all of them.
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

/** What a suite exercises: the files it is made of and the built-in tools its scenarios name. */
export interface SuiteDeclaration {
  /**
   * Repository files whose change moves the suite: its fixture and the helpers
   * it imports. The scope test fails when a fixture imports a relative module
   * that is neither listed here nor in `UNMAPPED_FIXTURE_IMPORTS`.
   */
  fixtures: readonly string[];
  /**
   * Built-in tools (the wire names of `Tool::name` in tools.rs) the suite's
   * scenarios name, in quotes, when they assert or score a call. The scope test
   * fails when a fixture quotes a tool that is not listed here, or lists one it
   * never quotes. A tool a scenario reaches by a built name or a pattern, or a
   * tool the model calls that no scenario scores, is not seen.
   */
  tools: readonly string[];
}

/**
 * Modules the fixtures import that no suite declares: the shared eval types,
 * environment, graph capture and end-state scoring. A change to one reaches no
 * suite through this map (it did not before the declarations either). Listed
 * so that a fixture importing a new helper fails the scope test until the
 * helper is declared or named here.
 */
export const UNMAPPED_FIXTURE_IMPORTS: readonly string[] = [
  "scripts/eval/types.ts",
  "scripts/eval/env.ts",
  "scripts/eval/graph.ts",
  "scripts/eval/end-state.ts",
];

/**
 * The remote tools (`tool-cli`, `tool-mcp`, `tool-rest` nodes) as one tool for
 * the map. No suite sets one up, so a change confined to them reaches none.
 */
export const REMOTE_TOOL = "remote_tool";

/** What each suite exercises. */
export const SUITE_DECLARATIONS: Record<EvalSuite, SuiteDeclaration> = {
  routing: {
    fixtures: ["scripts/eval/fixtures/routing.ts"],
    tools: [
      "create_node",
      "create_nodes_from_markdown",
      "create_relationship",
      "create_schema",
      "delete_node",
      "search_nodes",
      "search_semantic",
      "update_node",
      "update_schema",
      "update_task_status",
    ],
  },
  agent: {
    fixtures: ["scripts/eval/fixtures/agent-matrix.ts"],
    tools: [
      "create_node",
      "create_relationship",
      "create_schema",
      "get_node",
      "get_related_nodes",
      "resolve_query",
      "search_nodes",
      "search_semantic",
      "search_skills",
      "update_node",
    ],
  },
  decisions: {
    fixtures: ["scripts/eval/fixtures/decisions.ts"],
    tools: ["create_node", "create_schema", "get_node", "resolve_query", "search_nodes", "search_semantic", "update_node"],
  },
  grounding: {
    fixtures: ["scripts/eval/fixtures/grounding.ts", "scripts/eval/fixtures/seed-helpers.ts"],
    tools: ["create_relationship"],
  },
  tasks: {
    fixtures: ["scripts/eval/fixtures/tasks.ts", "scripts/eval/fixtures/seed-helpers.ts"],
    tools: [
      "add_comment",
      "create_node",
      "create_relationship",
      "create_task",
      "get_node",
      "reply_to_comment",
      "request_input",
      "search_nodes",
      "update_task_status",
    ],
  },
};

/**
 * Paths every suite reaches: local-agent guidance, built-in skills and prompt
 * assembly, the shipped SKILL.md and the seeds it is generated from (its text is
 * what an agent that runs the eval is told about NodeSpace), and the
 * local-agent runtime, daemon turn wiring and inference engine. A directory
 * ends in `/`.
 *
 * Excluded on purpose:
 * - `packages/agent/src/acp/`, `pty/`, `agent_catalog/`, `spawned.rs` and
 *   `golden/` do not run in the local-agent chat turn path.
 * - `scripts/eval/fixtures/*.test.ts` are unit tests of the fixture scoring
 *   functions, not the scenarios themselves.
 */
export const SHARED_PATHS: readonly string[] = [
  "packages/agent/src/seeds/guidance/",
  "packages/agent/src/seeds/skills/",
  "packages/agent/src/seeds/rules/agent/",
  "packages/agent/src/agent_guidance.rs",
  "packages/agent/src/prompt_assembler.rs",
  "packages/agent/src/skill_pipeline.rs",
  "packages/agent/src/skill_rules.rs",
  "packages/skill/SKILL.md",
  "packages/agent/src/seeds/skill-md/",
  "packages/agent/src/seeds/rules/skill-md/",
  "packages/agent/src/agent_types.rs",
  "packages/agent/src/local_agent/",
  "packages/daemon/src/services/local_agent_service.rs",
  "packages/daemon/src/services/chat_messages.rs",
  "packages/daemon/src/services/chat_pins.rs",
  "packages/daemon/src/services/chat_idle_gate.rs",
  "packages/nlp-engine/",
];

/** A file that implements one tool, inside a directory that is otherwise shared. */
export interface ToolPath {
  path: string;
  /** The built-in tool's wire name, or `REMOTE_TOOL`. */
  tool: string;
}

/**
 * Files confined to one tool. The map treats the file as the tool's and not as
 * part of the shared runtime around it: it reaches the suites that declare the
 * tool.
 *
 * The repository has few such files: the built-in tools are all in tools.rs,
 * which every turn runs, and the other `local_agent/` files that look
 * tool-specific are called from the turn loop (`deletion_confirmation.rs` holds
 * `landed_write`, `remote_tools.rs` wraps the executor of every turn,
 * `redaction.rs` is used by routing). What remains is code reached only when a
 * remote tool is called, which no suite sets up. These files reach NO suite, so
 * a change confined to them also skips the model-loading seam tests and the
 * promotion of eval results to baselines (`gate-seam.ts`), not only the evals.
 */
export const TOOL_PATHS: readonly ToolPath[] = [
  // Reached only through `call_remote`: the approval of a remote tool, the runner of each kind, what the runners share.
  { path: "packages/agent/src/local_agent/tool_approval.rs", tool: REMOTE_TOOL },
  { path: "packages/agent/src/local_agent/cli_runner.rs", tool: REMOTE_TOOL },
  { path: "packages/agent/src/local_agent/mcp_runner.rs", tool: REMOTE_TOOL },
  { path: "packages/agent/src/local_agent/rest_runner.rs", tool: REMOTE_TOOL },
  { path: "packages/agent/src/local_agent/net_policy.rs", tool: REMOTE_TOOL },
  { path: "packages/agent/src/local_agent/process.rs", tool: REMOTE_TOOL },
  // Compiled only for tests of the runners.
  { path: "packages/agent/src/local_agent/test_http.rs", tool: REMOTE_TOOL },
];

export interface EvalPathRule {
  /** Directory prefix (ending in `/`) or exact repository-relative file path. */
  path: string;
  /** The eval suites a change at `path` can affect. */
  suites: readonly EvalSuite[];
}

/**
 * The path rules the declarations give: each shared path reaches every suite,
 * each declared fixture reaches the suites that declare it, and each tool path
 * reaches the suites that declare its tool.
 */
export function buildPathRules(
  declarations: Record<EvalSuite, SuiteDeclaration>,
  shared: readonly string[],
  toolPaths: readonly ToolPath[],
): EvalPathRule[] {
  const rules: EvalPathRule[] = shared.map((path) => ({ path, suites: ALL_SUITES }));
  const fixtures = new Set(ALL_SUITES.flatMap((suite) => declarations[suite].fixtures));
  for (const path of fixtures) {
    rules.push({ path, suites: ALL_SUITES.filter((suite) => declarations[suite].fixtures.includes(path)) });
  }
  for (const { path, tool } of toolPaths) {
    rules.push({ path, suites: ALL_SUITES.filter((suite) => declarations[suite].tools.includes(tool)) });
  }
  return rules;
}

/** Changed-path map from repository paths to the eval suites they reach. */
export const EVAL_PATH_RULES: readonly EvalPathRule[] = buildPathRules(SUITE_DECLARATIONS, SHARED_PATHS, TOOL_PATHS);

/**
 * The pathspecs of the files whose change reaches `suite`, for `git diff`: the
 * paths of its rules, less the more specific rules inside them that do not
 * reach it (`:(exclude)` pathspecs), so the pathspecs and `suitesForPaths`
 * agree.
 */
export function pathsForSuite(suite: EvalSuite, rules: readonly EvalPathRule[] = EVAL_PATH_RULES): string[] {
  const reaching = rules.filter((rule) => rule.suites.includes(suite));
  const carved = rules.filter((rule) => !rule.suites.includes(suite) && reaching.some((r) => r.path !== rule.path && matchesRule(rule.path, r)));
  return [...reaching.map((rule) => rule.path), ...carved.map((rule) => `:(exclude)${rule.path}`)];
}

function matchesRule(file: string, rule: EvalPathRule): boolean {
  return rule.path.endsWith("/") ? file.startsWith(rule.path) : file === rule.path;
}

/**
 * The eval suites `files` reach, deduplicated and in `ALL_SUITES` order.
 * Pure, for testing and shared by `eval-run.ts` and `gate-seam.ts`.
 */
export function suitesForPaths(files: readonly string[], rules: readonly EvalPathRule[] = EVAL_PATH_RULES): EvalSuite[] {
  const hit = new Set<EvalSuite>();
  for (const raw of files) {
    const file = raw.trim();
    if (file === "") continue;
    // The most specific rule decides: a tool's own file inside a shared directory is the tool's.
    const rule = rules.filter((r) => matchesRule(file, r)).sort((a, b) => b.path.length - a.path.length)[0];
    for (const suite of rule?.suites ?? []) hit.add(suite);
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
