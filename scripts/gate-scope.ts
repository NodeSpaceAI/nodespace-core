#!/usr/bin/env bun
// Decides which test tiers a change reaches, for `bun run test:changed`
// (scripts/test-changed.ts, ADR-047). The merge gate (scripts/test-gate.ts)
// is unscoped except for one class of change, a seeded skill's text alone
// (isSeedSkillTextOnly), which it narrows the same way.
//
// Running the whole pyramid for a one-line Svelte change pays for compiling
// and testing the entire Rust workspace. Scoping is safe only if it is
// conservative, so the rule runs one way: a tier is skipped only when no
// changed file can reach it. A file this module does not recognize, or a
// change to the gate's own machinery, runs everything.
//
// "Changed" is the diff from the merge-base with origin/main to the working
// tree — every commit on this branch plus anything uncommitted, since the
// tests run against the working tree, not against HEAD.

import { $ } from "bun";

export const FULL_ENV_VAR = "NODESPACE_TEST_ALL";

export interface GateScope {
  /** Why everything runs, when it does; null for a scoped run. */
  fullReason: string | null;
  /** Happy-DOM unit tests and the Chromium browser tier. */
  frontend: boolean;
  /**
   * The Rust workspace's tests (nextest), nodespace-app-lib's unit tests, the
   * generated-TypeScript drift check, the node types sheet check and the
   * built-in shape record check (its snapshot, change log and inputs all live
   * under packages/core/).
   */
  rust: boolean;
  /** The skill package's tests. */
  skill: boolean;
  /** Tests of the tooling under scripts/. */
  scripts: boolean;
  /**
   * When set, the Rust tier is only these crates' tests (nextest `-p`), with
   * none of its workspace checks: the change reaches nothing else in Rust.
   * Null runs the whole tier.
   */
  rustCrates: readonly string[] | null;
}

const ALL: Omit<GateScope, "fullReason"> = { frontend: true, rust: true, skill: true, scripts: true, rustCrates: null };

/**
 * The seeded skills: one Markdown file each, its front matter and body, which
 * nodespace-agent compiles in as data (`skill_pipeline.rs`). Nothing that does
 * not link that crate reads them.
 */
export const SEED_SKILL_DIR = "packages/agent/src/seeds/skills/";

/**
 * The crates whose tests a seeded skill's text reaches: nodespace-agent and
 * every crate that links it. The app crates reach it only through a spawned
 * daemon, which the merge gate's Tauri-seam tests run. A test in
 * scripts/gate-scope.test.ts holds this list to the workspace's dependency
 * graph.
 */
export const AGENT_CRATES: readonly string[] = ["nodespace-agent", "nodespace-daemon", "nodespace-cli"];

/**
 * True when every changed file is a seeded skill's Markdown. Such a change
 * cannot reach the frontend, the scripts or skill package tests, clippy (no
 * code changed), the SKILL.md, generated-TypeScript, node types or shape
 * checks (none reads a skill seed), or the tests of a crate that does not link
 * nodespace-agent. It can reach the tests of the crates that do, and the
 * Tauri-seam tests, whose daemon seeds the skills when it opens a database.
 */
export function isSeedSkillTextOnly(files: string[]): boolean {
  return (
    files.length > 0 &&
    files.every((f) => f.startsWith(SEED_SKILL_DIR) && f.endsWith(".md") && !f.slice(SEED_SKILL_DIR.length).includes("/"))
  );
}

/** Crates of the Rust workspace, whole directories: fixtures and SQL count. */
const RUST_DIRS = [
  "packages/core/",
  "packages/agent/",
  "packages/daemon/",
  "packages/cli/",
  "packages/nlp-engine/",
  "packages/proto/",
  "packages/test-builders/",
  "packages/nodespace-types/",
  "packages/desktop-app/src-tauri/",
  "packages/desktop-app/app-lib/",
  "packages/desktop-app/app-build/",
];

/** Workspace-wide Rust inputs outside any one crate. */
const RUST_ROOT_FILES = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "rust-toolchain", ".config/nextest.toml"];

/**
 * Tooling fixtures Rust tests read: the eval golden files under scripts/ are
 * asserted by packages/agent's golden tests, so a change there must run Rust.
 */
const RUST_READ_SCRIPT_DIRS = ["scripts/eval/"];

/**
 * What the generated-TypeScript drift check reads besides the Rust wire types:
 * the committed output, the script that writes it and the Prettier config it
 * formats with. The check runs in the Rust tier (it compiles nodespace-types),
 * so a change to any of these reaches that tier.
 */
const GENERATED_TYPES_INPUTS = [
  "packages/desktop-app/src/lib/types/generated/",
  "packages/desktop-app/.prettierrc",
  "scripts/gen-types.ts",
  // The node types sheet check runs in the Rust tier too (it runs a
  // nodespace-core example); the sheet itself is under packages/core/.
  "scripts/check-node-types-doc.ts",
];

/**
 * The gate's own machinery. A change here can alter what any stage does, so
 * it is never allowed to scope itself down.
 */
const GATE_FILES = [
  "scripts/test-gate.ts",
  "scripts/gate-scope.ts",
  "scripts/gate-lock.ts",
  "scripts/gate-seam.ts",
  "scripts/gate-output.ts",
  "scripts/gate-disk.ts",
  "scripts/gate-stage.ts",
  "scripts/eval/scope.ts",
  "scripts/test-changed.ts",
  "scripts/test-app-units.ts",
  "scripts/setup-rust-tooling.ts",
  "scripts/merge-pr.ts",
  ".husky/",
  "package.json",
  "bun.lock",
];

/**
 * Prose and agent configuration that no stage reads. Not inert: anything under
 * packages/skill/ (its SKILL.md is checked) and any Markdown inside a Rust crate
 * (compiled in, so it is source).
 */
function isInert(file: string): boolean {
  if (file.startsWith("packages/skill/")) return false; // SKILL.md is checked
  // Crates compile Markdown in (include_str!, e.g. the agent's seed bodies),
  // so a .md inside a crate is source, not prose.
  if (RUST_DIRS.some((d) => file.startsWith(d))) return false;
  return file.endsWith(".md") || file.startsWith(".claude/") || file === ".gitignore";
}

/** The PR numbers a merge gate was started for (`--prs=12,13`), empty when none were given. */
export function parsePrs(argv: string[]): number[] {
  const raw = argv.find((a) => a.startsWith("--prs="))?.slice("--prs=".length) ?? "";
  return raw
    .split(",")
    .map((n) => Number(n))
    .filter((n) => Number.isInteger(n) && n > 0);
}

/**
 * The merge gate's `--base=<commit>`: the commit its stack sits on, which it
 * diffs against for isSeedSkillTextOnly. Null when absent or not a commit id,
 * which runs the full gate.
 */
export function parseBase(argv: string[]): string | null {
  const base = argv.find((a) => a.startsWith("--base="))?.slice("--base=".length) ?? "";
  return /^[0-9a-f]{7,64}$/.test(base) ? base : null;
}

/**
 * Maps changed files to the tiers they can reach. Pure, for testing. An empty
 * diff reaches none: main already passed the merge gate as it stands.
 */
export function classify(files: string[]): GateScope {
  if (isSeedSkillTextOnly(files)) {
    return { fullReason: null, frontend: false, rust: true, skill: false, scripts: false, rustCrates: AGENT_CRATES };
  }
  const scope: GateScope = { fullReason: null, frontend: false, rust: false, skill: false, scripts: false, rustCrates: null };
  for (const file of files) {
    const gateFile = GATE_FILES.find((g) => (g.endsWith("/") ? file.startsWith(g) : file === g));
    if (gateFile !== undefined) {
      return { fullReason: `the gate's own machinery changed (${file})`, ...ALL };
    }
    if (isInert(file)) continue;
    if (GENERATED_TYPES_INPUTS.some((g) => (g.endsWith("/") ? file.startsWith(g) : file === g))) scope.rust = true;
    if (RUST_ROOT_FILES.includes(file) || file.startsWith(".cargo/") || RUST_DIRS.some((d) => file.startsWith(d))) {
      scope.rust = true;
      continue;
    }
    if (file.startsWith("packages/skill/")) {
      // The CLI's SKILL.md generation tests and the agent's skill rules read
      // these files, so a skill change reaches Rust too.
      scope.skill = true;
      scope.rust = true;
      continue;
    }
    if (file.startsWith("scripts/")) {
      scope.scripts = true;
      if (RUST_READ_SCRIPT_DIRS.some((d) => file.startsWith(d))) scope.rust = true;
      continue;
    }
    if (file.startsWith("packages/desktop-app/")) {
      scope.frontend = true;
      continue;
    }
    return { fullReason: `unrecognized path (${file})`, ...ALL };
  }
  // Some scripts tests read Rust-side outputs (the eval golden fixtures are
  // written by the agent's golden tests). They take seconds, so any Rust
  // change runs them rather than tracking each coupling by hand.
  if (scope.rust) scope.scripts = true;
  // The effect allowlist scan (scripts/check-effect-allowlist.ts) is a scripts
  // test over the desktop app's source, so a frontend change reaches it.
  if (scope.frontend) scope.scripts = true;
  return scope;
}

/** Files changed from the merge-base with origin/main to the working tree. */
async function changedFiles(): Promise<string[]> {
  const base = (await $`git merge-base origin/main HEAD`.quiet().text()).trim();
  // --no-renames: a rename is listed by its destination alone otherwise, and
  // the path it left can matter as much as the one it arrived at.
  const committed = await $`git diff --name-only --no-renames ${base} HEAD`.quiet().text();
  const uncommitted = await $`git diff --name-only --no-renames HEAD`.quiet().text();
  const untracked = await $`git ls-files --others --exclude-standard`.quiet().text();
  const all = `${committed}\n${uncommitted}\n${untracked}`.split("\n").map((f) => f.trim());
  return [...new Set(all.filter((f) => f !== ""))];
}

/** The scope of the working diff. Anything that stops it from being computed runs everything. */
export async function gateScope(): Promise<GateScope> {
  if (process.env[FULL_ENV_VAR]) return { fullReason: `${FULL_ENV_VAR} is set`, ...ALL };
  try {
    return classify(await changedFiles());
  } catch (err) {
    return { fullReason: `could not diff against origin/main (${err instanceof Error ? err.message : String(err)})`, ...ALL };
  }
}

export function describeScope(scope: GateScope): string {
  if (scope.fullReason !== null) return `every tier — ${scope.fullReason}`;
  const tiers = ["frontend", "rust", "skill", "scripts"] as const;
  const named = (k: (typeof tiers)[number]) =>
    k === "rust" && scope.rustCrates !== null ? `rust (${scope.rustCrates.join(", ")} only)` : k;
  const on = tiers.filter((k) => scope[k]).map(named);
  const off = tiers.filter((k) => !scope[k]);
  return `scoped to this branch's changes — running: ${on.join(", ") || "nothing"}; skipping: ${off.join(", ") || "nothing"} (${FULL_ENV_VAR}=1 runs everything)`;
}
