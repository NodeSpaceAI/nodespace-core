// Guards the rule that a Rust test needing a model on disk never passes without
// it (outside packages/agent and the Tauri-seam tests, which scripts/gate-seam.test.ts
// covers): every ignored integration test of the four crates is reached by
// `bun run rust:test:model`, none returns early with a note, and the long tests
// no longer hide behind an environment switch.
//
// DOM-free on purpose: this file runs under `bun test scripts/`.
import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { REPO_ROOT } from "./eval/env";

const MODEL_CRATES = ["nlp-engine", "core", "daemon", "cli"] as const;

const scripts = JSON.parse(
  readFileSync(join(REPO_ROOT, "package.json"), "utf8"),
).scripts as Record<string, string>;

function integrationSources(crate: string): { file: string; source: string }[] {
  const dir = join(REPO_ROOT, "packages", crate, "tests", "it");
  return readdirSync(dir)
    .filter((f) => f.endsWith(".rs"))
    .map((f) => ({
      file: `packages/${crate}/tests/it/${f}`,
      source: readFileSync(join(dir, f), "utf8"),
    }));
}

describe("the lane for tests that need a model", () => {
  const lane = scripts["rust:test:model"] ?? "";

  test("runs the ignored integration tests of every crate that has one", () => {
    expect(lane).toContain("--run-ignored ignored-only");
    expect(lane).toContain("--test it");
    for (const crate of MODEL_CRATES) {
      const hasIgnored = integrationSources(crate).some(({ source }) =>
        /#\[ignore/.test(source),
      );
      if (hasIgnored) {
        expect(
          lane,
          `${crate} has ignored integration tests the lane must run`,
        ).toContain(`-p nodespace-${crate}`);
      }
    }
  });

  test("an ignored integration test says why, so a default run lists the reason", () => {
    for (const crate of MODEL_CRATES) {
      for (const { file, source } of integrationSources(crate)) {
        for (const match of source.matchAll(/#\[ignore([^\]]*)\]/g)) {
          expect(match[1], `${file} has an #[ignore] with no reason`).toMatch(
            /=\s*"/,
          );
        }
      }
    }
  });

  test("no integration test returns early with a skip note when its model is absent", () => {
    for (const crate of MODEL_CRATES) {
      for (const { file, source } of integrationSources(crate)) {
        expect(source, `${file} prints a skip note and passes`).not.toMatch(
          /eprintln!\(\s*"(SKIP|Skipping)/,
        );
        expect(
          source,
          `${file} checks the model with initialize, which succeeds without it`,
        ).not.toMatch(/initialize\(\)\.is_err\(\)/);
      }
    }
  });
});

describe("the long tests", () => {
  test("are ignored with a reason, not skipped by an environment switch", () => {
    for (const file of [
      "packages/core/src/db/sqlite_store/nodes.rs",
      "packages/core/src/services/node_service/hierarchy.rs",
    ]) {
      const source = readFileSync(join(REPO_ROOT, file), "utf8");
      expect(
        source,
        `${file} still gates tests on RUN_LONG_TESTS`,
      ).not.toContain("RUN_LONG_TESTS");
      expect(source).not.toContain("require_long_tests");
    }
  });

  test("run in rust:test:long, which selects ignored tests of both modules", () => {
    const lane = scripts["rust:test:long"] ?? "";
    expect(lane).toContain("--run-ignored ignored-only");
    expect(lane).toContain("large_subtree_chunking_tests");
    expect(lane).toContain("tree_size_limit_tests");
  });
});
