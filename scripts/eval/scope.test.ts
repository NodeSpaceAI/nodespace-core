// Covers the shared changed-path map (scripts/eval/scope.ts) read by both
// `bun run eval` (scripts/eval-run.ts) and the merge gate's Tauri-seam stage
// (scripts/gate-seam.ts via scripts/test-gate.ts).
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { SUITES } from "../eval-run";
import { REPO_ROOT } from "./env";
import { ALL_SUITES, changedBranchFiles, EVAL_PATH_RULES, pathsForSuite, reachesLocalAgent, suitesForPaths, type EvalSuite } from "./scope";

describe("ALL_SUITES and EVAL_PATH_RULES integrity", () => {
  test("matches the exact set of suites declared in scripts/eval-run.ts", () => {
    expect([...ALL_SUITES].map(String).sort()).toEqual(Object.keys(SUITES).sort());
  });

  test("every mapped repository path exists on disk, so a rename never silently stops matching", () => {
    for (const rule of EVAL_PATH_RULES) {
      const target = join(REPO_ROOT, rule.path);
      expect(existsSync(target), `mapped path missing: ${rule.path}`).toBe(true);
    }
  });
});

describe("suitesForPaths", () => {
  test.each([
    ["resident guidance seed", "packages/agent/src/seeds/guidance/tool-strategy-guide.md"],
    ["built-in skill seed", "packages/agent/src/seeds/skills/graph-editing.md"],
    ["local-agent rule fragment", "packages/agent/src/seeds/rules/agent/find-then-act.md"],
    ["compiled guidance", "packages/agent/src/agent_guidance.rs"],
    ["prompt assembler", "packages/agent/src/prompt_assembler.rs"],
    ["skill pipeline", "packages/agent/src/skill_pipeline.rs"],
    ["skill rules", "packages/agent/src/skill_rules.rs"],
    ["agent types", "packages/agent/src/agent_types.rs"],
    ["local agent loop", "packages/agent/src/local_agent/agent_loop.rs"],
    ["local agent routing", "packages/agent/src/local_agent/routing.rs"],
    ["local agent tools", "packages/agent/src/local_agent/tools.rs"],
    ["daemon local agent service", "packages/daemon/src/services/local_agent_service.rs"],
    ["daemon native chat messages", "packages/daemon/src/services/chat_messages.rs"],
    ["daemon chat pins", "packages/daemon/src/services/chat_pins.rs"],
    ["daemon chat idle gate", "packages/daemon/src/services/chat_idle_gate.rs"],
    ["nlp-engine chat inference", "packages/nlp-engine/src/chat/mod.rs"],
    ["nlp-engine embeddings", "packages/nlp-engine/src/embedding.rs"],
    ["nlp-engine Cargo.toml", "packages/nlp-engine/Cargo.toml"],
  ])("a change to %s (%s) reaches every eval suite", (_label, file) => {
    expect(suitesForPaths([file])).toEqual([...ALL_SUITES]);
    expect(reachesLocalAgent([file])).toBe(true);
  });

  test.each<[string, EvalSuite[]]>([
    ["scripts/eval/fixtures/routing.ts", ["routing"]],
    ["scripts/eval/fixtures/agent-matrix.ts", ["agent"]],
    ["scripts/eval/fixtures/decisions.ts", ["decisions"]],
    ["scripts/eval/fixtures/grounding.ts", ["grounding"]],
    ["scripts/eval/fixtures/tasks.ts", ["tasks"]],
    ["scripts/eval/fixtures/seed-helpers.ts", ["grounding", "tasks"]],
  ])("eval fixture %s reaches only its own suite(s)", (file, expected) => {
    expect(suitesForPaths([file])).toEqual(expected);
    expect(reachesLocalAgent([file])).toBe(true);
  });

  test.each([
    ["packages/skill/SKILL.md"],
    ["packages/agent/src/seeds/skill-md/schema-rules.md"],
    ["packages/agent/src/seeds/rules/skill-md/node-reference-link.md"],
  ])("the shipped SKILL.md and its seed %s reach all five suites", (file) => {
    expect(suitesForPaths([file])).toEqual([...ALL_SUITES]);
  });

  test("pathsForSuite lists the paths whose change reaches a suite", () => {
    expect(pathsForSuite("routing")).toContain("scripts/eval/fixtures/routing.ts");
    expect(pathsForSuite("routing")).toContain("packages/skill/SKILL.md");
    expect(pathsForSuite("routing")).not.toContain("scripts/eval/fixtures/tasks.ts");
  });

  test.each([
    ["AGENTS.md"],
    ["README.md"],
    ["packages/desktop-app/src/lib/stores/shared-node-store.svelte.ts"],
    ["packages/core/src/services/node_service/mod.rs"],
    ["packages/daemon/src/services/node_service.rs"],
    ["packages/daemon/src/services/acp_sessions.rs"],
    ["packages/agent/src/acp/mod.rs"],
    ["packages/agent/src/pty/mod.rs"],
    ["packages/agent/src/agent_catalog/mod.rs"],
    ["packages/agent/src/spawned.rs"],
    ["scripts/eval/fixtures/routing.test.ts"],
    ["scripts/eval/fixtures/decisions.test.ts"],
    ["scripts/test-gate.ts"],
    ["scripts/merge-task.ts"],
    ["scripts/eval/scope.ts"],
  ])("non-local-agent path %s reaches no eval suite", (file) => {
    expect(suitesForPaths([file])).toEqual([]);
    expect(reachesLocalAgent([file])).toBe(false);
  });

  test("unions multiple fixture paths in canonical suite order without duplicates", () => {
    expect(
      suitesForPaths([
        "AGENTS.md",
        "scripts/eval/fixtures/tasks.ts",
        "scripts/eval/fixtures/routing.ts",
        "scripts/eval/fixtures/seed-helpers.ts",
        "",
      ])
    ).toEqual(["routing", "grounding", "tasks"]);
  });

  test("an empty file list reaches no suite", () => {
    expect(suitesForPaths([])).toEqual([]);
    expect(reachesLocalAgent([])).toBe(false);
  });
});

describe("changedBranchFiles", () => {
  function git(cwd: string, ...args: string[]): string {
    const r = spawnSync("git", ["-C", cwd, ...args], { encoding: "utf8" });
    if (r.status !== 0) throw new Error(`git ${args.join(" ")} failed: ${r.stderr}`);
    return (r.stdout ?? "").trim();
  }

  test("diffs from merge-base even when baseRef is passed explicitly, ignoring later commits on the base branch", () => {
    const repo = mkdtempSync(join(tmpdir(), "eval-scope-git-"));
    try {
      git(repo, "init", "-b", "main");
      git(repo, "config", "user.email", "test@example.com");
      git(repo, "config", "user.name", "Test");

      writeFileSync(join(repo, "base.txt"), "initial\n");
      git(repo, "add", "base.txt");
      git(repo, "commit", "-m", "initial");
      const forkSha = git(repo, "rev-parse", "HEAD");

      // Fork a feature branch and commit a non-agent change.
      git(repo, "checkout", "-b", "feature");
      writeFileSync(join(repo, "branch.txt"), "from branch\n");
      git(repo, "add", "branch.txt");
      git(repo, "commit", "-m", "branch change");

      // Advance main after the fork with an unrelated local-agent commit.
      git(repo, "checkout", "main");
      mkdirSync(join(repo, "packages/agent/src/local_agent"), { recursive: true });
      writeFileSync(join(repo, "packages/agent/src/local_agent/routing.rs"), "// landed on main\n");
      git(repo, "add", "packages/agent/src/local_agent/routing.rs");
      git(repo, "commit", "-m", "unrelated main change");

      // Return to feature, add an uncommitted modification and an untracked file.
      git(repo, "checkout", "feature");
      writeFileSync(join(repo, "base.txt"), "modified uncommitted\n");
      writeFileSync(join(repo, "untracked.txt"), "new untracked\n");

      const fromBranchRef = changedBranchFiles("main", repo).sort();
      expect(fromBranchRef).toEqual(["base.txt", "branch.txt", "untracked.txt"]);
      expect(suitesForPaths(fromBranchRef)).toEqual([]);

      // Passing the exact ancestor SHA produces the same result.
      expect(changedBranchFiles(forkSha, repo).sort()).toEqual(["base.txt", "branch.txt", "untracked.txt"]);
    } finally {
      rmSync(repo, { recursive: true, force: true });
    }
  });
});
