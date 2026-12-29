// Covers test:changed's change scoping (scripts/gate-scope.ts). The property
// that matters is one-directional: a skipped tier must be one no changed file
// can reach. Every uncertain case has to fall back to every tier, so most of
// these tests pin that fallback.
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { describe, expect, test } from "bun:test";
import { $ } from "bun";
import { AGENT_CRATES, classify, describeScope, isSeedSkillTextOnly, parseBase, parsePrs } from "./gate-scope";

const NONE = { frontend: false, rust: false, skill: false, scripts: false, rustCrates: null };

describe("classify", () => {
  test("a Svelte component change runs the frontend tiers and the scripts tests (the effect allowlist scan)", () => {
    expect(classify(["packages/desktop-app/src/lib/design/components/base-node.svelte"])).toEqual({
      fullReason: null,
      ...NONE,
      frontend: true,
      scripts: true,
    });
  });

  test("a Rust change runs Rust and the (seconds-long) scripts tests, not the frontend tiers", () => {
    const scope = classify(["packages/core/src/services/node_service/mod.rs"]);
    expect(scope).toEqual({ fullReason: null, ...NONE, rust: true, scripts: true });
  });

  test.each([
    "Cargo.lock",
    "packages/desktop-app/src-tauri/tauri.conf.json",
    "packages/desktop-app/app-lib/src/lib.rs",
    "packages/desktop-app/app-build/src/bundle_entries.rs",
    "packages/core/tests/fixtures/data.json",
    "packages/proto/proto/nodespace.proto",
    ".cargo/config.toml",
  ])("%s counts as a Rust input", (file) => {
    expect(classify([file]).rust).toBe(true);
  });

  test("the nextest config runs the Rust tier (and scripts with it), not every tier", () => {
    expect(classify([".config/nextest.toml"])).toEqual({ fullReason: null, ...NONE, rust: true, scripts: true });
  });

  test("a skill change runs the skill tier and Rust, whose tests read the skill's files", () => {
    expect(classify(["packages/skill/SKILL.md"])).toEqual({
      fullReason: null,
      ...NONE,
      skill: true,
      rust: true,
      scripts: true,
    });
  });

  test("the eval golden fixtures under scripts/ also run Rust, whose tests assert them", () => {
    expect(classify(["scripts/eval/golden/case-1.json"]).rust).toBe(true);
  });

  test("the node types sheet check runs in the Rust tier, so its script, sheet and example reach it", () => {
    for (const file of [
      "scripts/check-node-types-doc.ts",
      "packages/core/shape-record/node-types.md",
      "packages/core/examples/dump_core_schemas.rs",
    ]) {
      const scope = classify([file]);
      expect(scope.fullReason).toBeNull();
      expect(scope.rust).toBe(true);
    }
  });

  test("the shape record check runs in the Rust tier, so everything that can change the snapshot reaches it", () => {
    for (const file of [
      "packages/core/shape-record/current.json",
      "packages/core/shape-record/change-log.json",
      "packages/core/shape-record/snapshots/baseline.json",
      "packages/core/src/models/core_schemas.rs",
      "packages/core/src/db/schema.rs",
      "packages/core/examples/shape_record.rs",
      "packages/nodespace-types/src/schema.rs",
    ]) {
      expect(classify([file]).rust).toBe(true);
    }
  });

  test("a tooling script change runs only the scripts tests", () => {
    expect(classify(["scripts/gh-utils.ts"])).toEqual({ fullReason: null, ...NONE, scripts: true });
  });

  test("prose and agent config run no test tiers", () => {
    expect(classify(["CLAUDE.md", "README.md", ".claude/skills/run-app/SKILL.md"])).toEqual({
      fullReason: null,
      ...NONE,
    });
  });

  test("Markdown inside a Rust crate is compiled in, so it reaches the Rust tier", () => {
    expect(classify(["packages/agent/src/seeds/skills/example/body.md"])).toEqual({
      fullReason: null,
      ...NONE,
      rust: true,
      scripts: true,
    });
    expect(classify(["packages/cli/README.md"]).rust).toBe(true);
    // The test-builders crate and its recorded ceiling are Rust inputs: the scan in it reads every crate.
    expect(classify(["packages/test-builders/literal-ceiling.json"]).rust).toBe(true);
  });

  test("a seeded skill's text alone runs only the tests of the crates that link nodespace-agent", () => {
    const files = ["packages/agent/src/seeds/skills/graph-editing.md", "packages/agent/src/seeds/skills/new-skill.md"];
    expect(isSeedSkillTextOnly(files)).toBe(true);
    expect(classify(files)).toEqual({ fullReason: null, ...NONE, rust: true, rustCrates: AGENT_CRATES });
    expect(describeScope(classify(files))).toContain("rust (nodespace-agent, nodespace-daemon, nodespace-cli only)");
  });

  test.each([
    [[]],
    [["packages/agent/src/seeds/skills/graph-editing.md", "packages/agent/src/skill_pipeline.rs"]],
    [["packages/agent/src/seeds/rules/agent/find-then-act.md"]],
    [["packages/agent/src/seeds/guidance/identity.md"]],
    [["packages/agent/src/seeds/skills/example/body.md"]],
    [["packages/agent/src/seeds/skills/notes.txt"]],
  ])("%j is not a seeded skill's text alone, so it is not narrowed", (files) => {
    expect(isSeedSkillTextOnly(files)).toBe(false);
    expect(classify(files).rustCrates).toBeNull();
  });

  test("the crates a seeded skill reaches are nodespace-agent and every crate that links it", async () => {
    const metadata = await $`cargo metadata --format-version 1 --no-deps`.quiet().json();
    const deps = new Map<string, string[]>(
      metadata.packages.map((p: { name: string; dependencies: { name: string }[] }) => [p.name, p.dependencies.map((d) => d.name)])
    );
    const reaches = (name: string, seen = new Set<string>()): boolean =>
      name === "nodespace-agent" ||
      (!seen.has(name) && (deps.get(name) ?? []).some((d) => deps.has(d) && reaches(d, seen.add(name))));
    const linking = [...deps.keys()].filter((name) => reaches(name)).sort();
    expect([...AGENT_CRATES].sort()).toEqual(linking);
  }, 60_000);

  test("Markdown outside the Rust crates stays inert", () => {
    expect(classify(["packages/desktop-app/README.md", "docs/guide.md"])).toEqual({ fullReason: null, ...NONE });
  });

  test("mixed changes union their stages", () => {
    const scope = classify(["packages/desktop-app/src/routes/+page.svelte", "packages/cli/src/main.rs"]);
    expect(scope).toEqual({ fullReason: null, ...NONE, frontend: true, rust: true, scripts: true });
  });

  test.each([
    "scripts/test-gate.ts",
    "scripts/gate-scope.ts",
    "scripts/gate-lock.ts",
    "scripts/gate-seam.ts",
    "scripts/gate-stage.ts",
    "scripts/gate-disk.ts",
    "scripts/eval/scope.ts",
    "scripts/test-changed.ts",
    "package.json",
    "bun.lock",
    ".husky/pre-push",
  ])("a change to the gate's own machinery (%s) runs everything", (file) => {
    const scope = classify([file]);
    expect(scope.fullReason).not.toBeNull();
    expect(scope.frontend && scope.rust && scope.skill && scope.scripts).toBe(true);
  });

  test("an unrecognized path runs everything rather than guessing", () => {
    const scope = classify(["packages/brand-new-package/index.ts"]);
    expect(scope.fullReason).toContain("unrecognized path");
    expect(scope.rust && scope.frontend).toBe(true);
  });

  test("an empty diff reaches no tier: main already passed the merge gate", () => {
    expect(classify([])).toEqual({ fullReason: null, ...NONE });
  });
});

test("describeScope names what runs, what is skipped, and the override", () => {
  const text = describeScope(classify(["packages/desktop-app/src/app.css"]));
  expect(text).toContain("running: frontend, scripts");
  expect(text).toContain("skipping: rust, skill");
  expect(text).toContain("NODESPACE_TEST_ALL=1");
});

describe("parseBase", () => {
  test("reads the merge gate's base commit", () => {
    expect(parseBase(["--mode=merge", "--base=2ceadb8b3e"])).toBe("2ceadb8b3e");
  });

  test.each([[["--mode=merge"]], [["--base="]], [["--base=main"]], [["--base=abc; rm -rf ."]]])(
    "%j has no usable base, so the full gate runs",
    (argv) => {
      expect(parseBase(argv)).toBeNull();
    }
  );
});

describe("parsePrs", () => {
  test("reads the PR numbers of a merge gate and ignores anything else", () => {
    expect(parsePrs(["--mode=merge", "--prs=12,13"])).toEqual([12, 13]);
    expect(parsePrs(["--prs=7,x,-3,0"])).toEqual([7]);
    expect(parsePrs(["--mode=merge"])).toEqual([]);
  });
});
