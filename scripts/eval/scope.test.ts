// Covers the shared changed-path map (scripts/eval/scope.ts) read by both
// `bun run eval` (scripts/eval-run.ts) and the merge gate's Tauri-seam stage
// (scripts/gate-seam.ts via scripts/test-gate.ts).
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { SUITES } from "../eval-run";
import { REPO_ROOT } from "./env";
import {
  ALL_SUITES,
  buildPathRules,
  changedBranchFiles,
  EVAL_PATH_RULES,
  pathsForSuite,
  reachesLocalAgent,
  REMOTE_TOOL,
  SHARED_PATHS,
  SUITE_DECLARATIONS,
  suitesForPaths,
  TOOL_PATHS,
  type EvalSuite,
  UNMAPPED_FIXTURE_IMPORTS,
  type SuiteDeclaration,
} from "./scope";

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

/** The wire names of the built-in tools, read from the `Tool::name` match in tools.rs. */
function builtInToolNames(): string[] {
  const source = readFileSync(join(REPO_ROOT, "packages/agent/src/local_agent/tools.rs"), "utf8");
  const start = source.indexOf("pub fn name(self)");
  const end = source.indexOf("pub const fn seed_id", start);
  expect(start).toBeGreaterThan(-1);
  expect(end).toBeGreaterThan(start);
  return [...source.slice(start, end).matchAll(/Tool::\w+ => "([a-z_]+)"/g)].map((m) => m[1]);
}

describe("each suite declares what it exercises", () => {
  const tools = builtInToolNames();

  test("the built-in tool names were read", () => {
    expect(tools.length).toBeGreaterThan(25);
    expect(tools).toContain("search_nodes");
  });

  test("every suite has a declaration, and every file it declares exists", () => {
    expect(Object.keys(SUITE_DECLARATIONS).sort()).toEqual([...ALL_SUITES].sort());
    for (const suite of ALL_SUITES) {
      for (const file of SUITE_DECLARATIONS[suite].fixtures) {
        expect(existsSync(join(REPO_ROOT, file)), `${suite} declares a missing file: ${file}`).toBe(true);
      }
    }
  });

  test("a fixture imports only modules its suite declares or the unmapped list names, so a new helper forces a declaration", () => {
    const importOf = /(?:from|import)\s+["'](\.{1,2}\/[^"']+)["']/g;
    for (const suite of ALL_SUITES) {
      for (const file of SUITE_DECLARATIONS[suite].fixtures) {
        const text = readFileSync(join(REPO_ROOT, file), "utf8");
        for (const m of text.matchAll(importOf)) {
          const target = relative(REPO_ROOT, resolve(dirname(join(REPO_ROOT, file)), m[1]));
          const known = SUITE_DECLARATIONS[suite].fixtures.includes(target) || UNMAPPED_FIXTURE_IMPORTS.includes(target);
          expect(known, `${file} (${suite}) imports ${target}, which no declaration or unmapped list names`).toBe(true);
        }
      }
    }
  });

  test("the unmapped imports exist and no suite also declares one", () => {
    for (const file of UNMAPPED_FIXTURE_IMPORTS) {
      expect(existsSync(join(REPO_ROOT, file)), `unmapped import missing: ${file}`).toBe(true);
      for (const suite of ALL_SUITES) expect(SUITE_DECLARATIONS[suite].fixtures).not.toContain(file);
    }
  });

  test("a suite declares exactly the built-in tools its fixture files name, so a new tool in a scenario forces a declaration", () => {
    for (const suite of ALL_SUITES) {
      const text = SUITE_DECLARATIONS[suite].fixtures.map((f) => readFileSync(join(REPO_ROOT, f), "utf8")).join("\n");
      const named = tools.filter((t) => new RegExp(`["'\`]${t}["'\`]`).test(text));
      expect([...SUITE_DECLARATIONS[suite].tools].sort(), `the tools ${suite} names`).toEqual(named.sort());
    }
  });

  test("a declared tool is a built-in tool, and a tool path names a built-in tool or the remote tools", () => {
    for (const suite of ALL_SUITES) {
      for (const tool of SUITE_DECLARATIONS[suite].tools) expect(tools, `${suite} declares ${tool}`).toContain(tool);
    }
    for (const { path, tool } of TOOL_PATHS) {
      expect(tool === REMOTE_TOOL || tools.includes(tool), `${path} names ${tool}`).toBe(true);
      expect(existsSync(join(REPO_ROOT, path)), `tool path missing: ${path}`).toBe(true);
    }
  });

  test("no suite declares the remote tools: none of them sets one up", () => {
    for (const suite of ALL_SUITES) expect(SUITE_DECLARATIONS[suite].tools).not.toContain(REMOTE_TOOL);
  });

  test("every shared path exists on disk", () => {
    for (const path of SHARED_PATHS) expect(existsSync(join(REPO_ROOT, path)), `shared path missing: ${path}`).toBe(true);
  });
});

describe("buildPathRules maps a diff from the declarations alone", () => {
  const decl = (fixtures: string[], tools: string[]): SuiteDeclaration => ({ fixtures, tools });
  const declarations: Record<EvalSuite, SuiteDeclaration> = {
    routing: decl(["f/routing.ts"], ["t_one", "t_two"]),
    agent: decl(["f/agent.ts"], ["t_two"]),
    decisions: decl(["f/decisions.ts"], []),
    grounding: decl(["f/grounding.ts", "f/shared.ts"], ["t_three"]),
    tasks: decl(["f/tasks.ts", "f/shared.ts"], ["t_two", "t_three"]),
  };
  const rules = buildPathRules(declarations, ["guidance/"], [
    { path: "agent/tool_one.rs", tool: "t_one" },
    { path: "agent/tool_two.rs", tool: "t_two" },
    { path: "agent/tool_nobody.rs", tool: "t_nobody" },
    { path: "guidance/carved.md", tool: "t_three" },
  ]);

  test("a change to a suite's declared fixture reaches that suite, and a shared fixture reaches every suite declaring it", () => {
    expect(suitesForPaths(["f/decisions.ts"], rules)).toEqual(["decisions"]);
    expect(suitesForPaths(["f/shared.ts"], rules)).toEqual(["grounding", "tasks"]);
  });

  test("a change confined to one tool reaches only the suites that declare it", () => {
    expect(suitesForPaths(["agent/tool_one.rs"], rules)).toEqual(["routing"]);
    expect(suitesForPaths(["agent/tool_two.rs"], rules)).toEqual(["routing", "agent", "tasks"]);
  });

  test("a change to a tool no suite declares reaches none", () => {
    expect(suitesForPaths(["agent/tool_nobody.rs"], rules)).toEqual([]);
  });

  test("shared guidance reaches every suite, and the most specific rule wins inside a shared directory", () => {
    expect(suitesForPaths(["guidance/core.md"], rules)).toEqual([...ALL_SUITES]);
    expect(suitesForPaths(["guidance/carved.md"], rules)).toEqual(["grounding", "tasks"]);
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

  test("pathsForSuite excludes the tool files carved out of a directory that reaches the suite", () => {
    for (const suite of ALL_SUITES) {
      expect(pathsForSuite(suite)).toContain("packages/agent/src/local_agent/");
      expect(pathsForSuite(suite)).toContain(":(exclude)packages/agent/src/local_agent/cli_runner.rs");
      expect(pathsForSuite(suite)).toContain(":(exclude)packages/agent/src/local_agent/test_http.rs");
      expect(pathsForSuite(suite)).not.toContain(":(exclude)packages/agent/src/local_agent/remote_tools.rs");
    }
  });

  test.each([
    ["the deletion confirmation, whose landed_write guards every write", "packages/agent/src/local_agent/deletion_confirmation.rs"],
    ["the remote tool host, which wraps the executor of every turn", "packages/agent/src/local_agent/remote_tools.rs"],
    ["the redaction routing uses", "packages/agent/src/local_agent/redaction.rs"],
    ["a new file nobody has mapped", "packages/agent/src/local_agent/brand_new.rs"],
  ])("%s (%s) is part of the shared runtime and reaches every suite", (_label, file) => {
    expect(suitesForPaths([file])).toEqual([...ALL_SUITES]);
  });

  test.each([
    ["remote tool approval", "packages/agent/src/local_agent/tool_approval.rs"],
    ["tool-cli runner", "packages/agent/src/local_agent/cli_runner.rs"],
    ["tool-mcp runner", "packages/agent/src/local_agent/mcp_runner.rs"],
    ["tool-rest runner", "packages/agent/src/local_agent/rest_runner.rs"],
    ["runner network policy", "packages/agent/src/local_agent/net_policy.rs"],
    ["runner process launcher", "packages/agent/src/local_agent/process.rs"],
    ["test-only HTTP server of the runners", "packages/agent/src/local_agent/test_http.rs"],
  ])("a change confined to the remote tools (%s, %s) reaches no suite: none sets one up", (_label, file) => {
    expect(suitesForPaths([file])).toEqual([]);
    expect(reachesLocalAgent([file])).toBe(false);
  });

  test("every file in TOOL_PATHS is pinned by name above, so dropping one fails a test", () => {
    const pinned = [
      "tool_approval.rs",
      "cli_runner.rs",
      "mcp_runner.rs",
      "rest_runner.rs",
      "net_policy.rs",
      "process.rs",
      "test_http.rs",
    ].map((f) => `packages/agent/src/local_agent/${f}`);
    expect(TOOL_PATHS.map((t) => t.path).sort()).toEqual([...pinned].sort());
    for (const path of pinned) expect(suitesForPaths([path]), path).toEqual([]);
  });

  test("an exact-file rule matches that file and not one whose name starts with it", () => {
    expect(suitesForPaths(["packages/agent/src/local_agent/process.rs"])).toEqual([]);
    // Falls to the shared directory, not to the carved-out file's reach.
    expect(suitesForPaths(["packages/agent/src/local_agent/process.rs.orig"])).toEqual([...ALL_SUITES]);
    expect(suitesForPaths(["packages/agent/src/local_agent/process.rsx"])).toEqual([...ALL_SUITES]);
    expect(suitesForPaths(["scripts/eval/fixtures/routing.ts.bak"])).toEqual([]);
  });

  test("the rest of the local-agent runtime still reaches every suite, next to the carved-out tool files", () => {
    expect(suitesForPaths(["packages/agent/src/local_agent/agent_loop.rs", "packages/agent/src/local_agent/cli_runner.rs"])).toEqual([...ALL_SUITES]);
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

  test("a branch confined to the remote tools reaches no suite, and git agrees with the exclusions of pathsForSuite", () => {
    const repo = mkdtempSync(join(tmpdir(), "eval-scope-tool-"));
    const file = "packages/agent/src/local_agent/cli_runner.rs";
    try {
      git(repo, "init", "-b", "main");
      git(repo, "config", "user.email", "test@example.com");
      git(repo, "config", "user.name", "Test");
      mkdirSync(join(repo, "packages/agent/src/local_agent"), { recursive: true });
      writeFileSync(join(repo, file), "// before\n");
      writeFileSync(join(repo, "packages/agent/src/local_agent/deletion_confirmation.rs"), "// held\n");
      git(repo, "add", "-A");
      git(repo, "commit", "-m", "base");
      const base = git(repo, "rev-parse", "HEAD");
      git(repo, "checkout", "-b", "feature");
      writeFileSync(join(repo, file), "// after\n");
      git(repo, "commit", "-am", "change one runner");

      expect(suitesForPaths(changedBranchFiles("main", repo))).toEqual([]);
      const differs = (suite: EvalSuite) => spawnSync("git", ["-C", repo, "diff", "--quiet", base, "HEAD", "--", ...pathsForSuite(suite)]).status;
      for (const suite of ALL_SUITES) expect(differs(suite)).toBe(0);

      writeFileSync(join(repo, "packages/agent/src/local_agent/deletion_confirmation.rs"), "// held, changed\n");
      git(repo, "commit", "-am", "change the shared deletion confirmation");
      expect(suitesForPaths(changedBranchFiles("main", repo))).toEqual([...ALL_SUITES]);
      for (const suite of ALL_SUITES) expect(differs(suite)).toBe(1);
    } finally {
      rmSync(repo, { recursive: true, force: true });
    }
  });
});
