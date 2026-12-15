#!/usr/bin/env bun

/**
 * The local gate, in two modes (ADR-047). This repo has no CI runner for
 * tests; this script is the only gate.
 *
 * - `push` (the default, run by the Husky pre-push hook): lint, the
 *   app-version drift check and the
 *   source-scan checks (code boundary, node-type literals, lifecycle reads,
 *   effect allowlist)
 *   only. Seconds, and it takes no lock. A push only publishes a branch; the merge is what
 *   changes main, and the merge gate tests it. Test the tiers a change
 *   reaches while developing, with `bun run test:changed`.
 * - `merge` (`--mode=merge`, run by `bun run merge <PR#>`): lint, then the
 *   full pyramid — every unit tier, workspace clippy, the daemon build, the
 *   SKILL.md, generated-TypeScript and node types sheet drift checks and
 *   the Tauri-seam tests — unscoped, on the PR rebased onto current main.
 *   The only automated test run a change gets. One exception: given
 *   `--base=<commit>` (merge-pr.ts passes the commit the stack sits on), a
 *   stack that changes only seeded skills' text runs lint, the tests of the
 *   crates that link nodespace-agent and the Tauri-seam tests, which is all
 *   that text can reach (gate-scope.ts isSeedSkillTextOnly).
 *
 * The merge gate holds the machine slot (gate-lock.ts) from its first compile
 * until it exits. Tests starve into timeouts on correct code when another
 * compile or test run shares the machine, and a Rust build beside a merge's
 * tests roughly doubled the gate's runtime even under `nice`.
 *
 * Every stage has a timeout (gate-stage.ts). A stage that exceeds it is
 * killed with its process tree and fails the gate, which releases its locks.
 *
 * Output: each stage's full output goes to a log file, and the gate prints
 * one line per stage (plus the log's tail when a stage fails). The gate runs
 * in whatever session started it, and that session may not be reading its
 * output — an unwatched terminal. Streaming tens of thousands of test lines
 * into an unread pipe fills it and blocks the gate mid-test while it holds
 * the machine slot, so every queued run waits until someone looks at that
 * session. A few lines can't fill a pipe.
 *
 * The push mode activates once Husky has wired it in via the `prepare`
 * script (i.e. after `bun install`).
 *
 * Bypass: git push --no-verify. Reserved for WIP Handoff Commits and
 * non-executable diffs (see CLAUDE.md).
 */

import { $ } from "bun";
import { existsSync, realpathSync } from "node:fs";
import { join, resolve } from "node:path";
import { AGENT_CRATES, isSeedSkillTextOnly, parseBase, parsePrs, SEED_SKILL_DIR } from "./gate-scope";
import { acquireGateLock, DISABLE_ENV_VAR, formatBusyRefusal, isPidAlive, MACHINE_LOCK_PATH, MACHINE_SLOT_WHAT, MODEL_LOCK_PATH, MODEL_SLOT_WHAT, MODEL_WAIT_CAP_MS, registerLockRelease } from "./gate-lock";
import { runSeamStages } from "./gate-seam";
import { ensureSccacheServer, SCCACHE_CACHE_SIZE, sccacheServerUds } from "./gate-sccache";
import {
  crateTests,
  createLogDir,
  GATE_INFRA_EXIT,
  killActiveStages,
  runStage,
  TIERS,
  type StageSpec,
} from "./gate-stage";
import { TOOLS_DIR } from "./setup-rust-tooling";
import { formatDepsResult, formatPruneResult, freeGiB, freeSpaceRefusal, GATE_INCREMENTAL, pruneDeps, pruneIncremental } from "./gate-disk";

export type GateMode = "push" | "merge";

/** `--mode=merge` selects the full pre-merge gate; anything else is a push. */
export function parseMode(argv: string[]): GateMode {
  return argv.includes("--mode=merge") ? "merge" : "push";
}

const mode = parseMode(process.argv.slice(2));
const merge = mode === "merge";

/**
 * Files changed by the merge stack against `--base=<commit>`. Null in push
 * mode, when `--base` is absent, or when the diff cannot be read — in which
 * case the gate falls back to the full pyramid and runs the model-loading seam
 * tests conservatively.
 */
async function readStackChangedFiles(): Promise<string[] | null> {
  const base = parseBase(process.argv.slice(2));
  if (!merge || base === null) return null;
  try {
    const diff = await $`git diff --name-only --no-renames ${base} HEAD`.quiet().text();
    return diff
      .split("\n")
      .map((f) => f.trim())
      .filter((f) => f !== "");
  } catch {
    return null;
  }
}
const stackFiles = await readStackChangedFiles();
const seedTextOnly = stackFiles !== null && isSeedSkillTextOnly(stackFiles);

const MINUTE = 60_000;

/** How long the merge gate waits for the machine slot before failing. */
const MACHINE_SLOT_WAIT_CAP_MS = 2 * 60 * MINUTE;

/** `path` with symlinks resolved — a worktree's `.tools` links to the primary's. */
function realpathOrSelf(path: string): string {
  try {
    return realpathSync(path);
  } catch {
    return resolve(path);
  }
}

// Gate builds compile workspace crates incrementally, like development builds
// (the dev profile's default). The gate once turned it off so sccache could
// cache workspace crates, back when every push compiled in its own worktree.
// Now only the persistent gate checkout compiles, where an unchanged crate is
// already fresh in target/ and a changed one never hits the cache — so that
// bought nothing, and cost the recompile after every rebase: rebuilding the
// test binaries after a real nodespace-core edit took 39-64s without
// incremental and 13-15s with it.

// Gate builds go through the repository's own sccache (scripts/setup-rust-
// tooling.ts), configured here so the gate doesn't depend on the checkout's
// generated `.cargo/config.toml`; these variables take precedence over it.
// It shares its cache directory in `.tools/` with development builds
// (devRustcWrapper, ./gate-sccache.ts) but not its server: sccache compiles
// in the server process, so each checkout's builds keep a server of their
// own, and this gate's private unix socket (sccacheServerUds) keeps it apart
// from every development server and from another OS user's gate.
const sccache = join(realpathOrSelf(TOOLS_DIR), "bin", "sccache");
if (existsSync(sccache)) {
  process.env.RUSTC_WRAPPER = sccache;
  process.env.CMAKE_C_COMPILER_LAUNCHER = sccache;
  process.env.CMAKE_CXX_COMPILER_LAUNCHER = sccache;
  process.env.SCCACHE_DIR = join(realpathOrSelf(TOOLS_DIR), "sccache-cache");
  process.env.SCCACHE_CACHE_SIZE = SCCACHE_CACHE_SIZE;
  process.env.SCCACHE_SERVER_UDS = sccacheServerUds(process.getuid?.() ?? 0);
  // One start here, before the parallel stages: clients that each start the
  // server race for its socket and fail with "Server startup failed: File exists".
  ensureSccacheServer(sccache, process.env);
}

// A disk too full or read-only for the stage logs is this machine's fault.
const logDir = (() => {
  try {
    return createLogDir(mode);
  } catch (err) {
    console.error(`\n✗ Could not create the stage log directory: ${err instanceof Error ? err.message : String(err)}\n`);
    return process.exit(GATE_INFRA_EXIT);
  }
})();

/** Set by the first failing stage; see run(). */
let failed = false;

/**
 * Runs a stage, and stops the gate if it fails. Concurrent stages are killed
 * first (killActiveStages), and a stage that fails only because of that kill
 * waits for the exit rather than reporting a second failure.
 */
async function run(stage: StageSpec) {
  // Once the gate is failing, a lane whose stage just finished starts nothing
  // new: the kill below only reaches stages already running, and one started
  // during its grace period would outlive the gate and the machine slot.
  if (failed) return new Promise<never>(() => {});
  let passed: boolean;
  // A stage that can't even start (e.g. its log can't be opened) is this
  // machine's fault, not the code's — decided by this stage alone, so a
  // sibling lane's failure can't relabel a real one.
  let couldNotRun = false;
  try {
    passed = await runStage(stage, logDir);
  } catch (err) {
    console.error(`\n${stage.label} could not run: ${err instanceof Error ? err.message : String(err)}`);
    couldNotRun = true;
    passed = false;
  }
  if (passed) return;
  if (failed) return new Promise<never>(() => {});
  failed = true;
  await killActiveStages();
  if (merge) {
    console.error(`\n✗ ${stage.label} failed — merge blocked.`);
    console.error("  Fix the failure, push, and re-run: bun run merge <PR#>\n");
  } else {
    console.error(`\n✗ ${stage.label} failed — push blocked.`);
    console.error("  Fix it (bun run quality:fix fixes most lint), or if this is a WIP Handoff Commit");
    console.error("  (see CLAUDE.md), bypass with: git push --no-verify\n");
  }
  process.exit(couldNotRun ? GATE_INFRA_EXIT : 1);
}

// A merge gate always takes the machine slot; refuse the opt-out before any work.
if (merge && process.env[DISABLE_ENV_VAR]) {
  console.error(`\n✗ ${DISABLE_ENV_VAR} is set; the merge gate always takes the machine slot. Unset it and re-run.\n`);
  process.exit(GATE_INFRA_EXIT);
}

console.log(
  !merge
    ? "\n▶ Push check: lint only. Tests run once, before merge: bun run merge <PR#>"
    : seedTextOnly
      ? `\n▶ Merge gate: the stack changes only seeded skills' text (${SEED_SKILL_DIR}), so it runs lint, the ${AGENT_CRATES.join(", ")} tests and the Tauri-seam tests.`
      : "\n▶ Merge gate: full pyramid on the rebased PR."
);
console.log(`  stage logs: ${logDir}\n`);

// ── Lint (both modes) ──────────────────────────────────────────────────────
// A push's lint runs at low priority so it yields to a merge gate's tests.
await run({
  label: "quality:scripts:check (scripts/ lint + typecheck)",
  command: "bun run quality:scripts:check",
  timeoutMs: 10 * MINUTE,
  nice: !merge,
});
// The design-token gate (Stylelint over CSS and Svelte <style> blocks). It is
// wired into the desktop-app quality scripts, but nothing automated runs those
// and this repo has no CI, so without this line the gate depends on someone
// remembering to run it — documentation rather than enforcement.
await run({
  label: "quality:design-tokens (design-token drift)",
  command: "bun run --cwd packages/desktop-app quality:design-tokens",
  timeoutMs: 5 * MINUTE,
  nice: !merge,
});
// App-version drift between tauri.conf.json and its siblings. A push is the
// only check `bun run release`'s version-bump commit gets on its way to main,
// so this runs at push time, not only in the merge gate.
await run({
  label: "check-version-sync (app version drift)",
  command: "bun run scripts/check-version-sync.ts",
  timeoutMs: 5 * MINUTE,
  nice: !merge,
});
// The code-boundary hard ban (ADR-081 section 8): fails on any marker hit outside
// the allowlist. test:changed skips the scripts tier for .md-only diffs, which is
// where most out-of-place prose lands, so a push is the first
// automated check such a change gets. In merge mode this runs before the machine
// slot, so a hit fails in seconds instead of minutes into a gate run.
await run({
  label: "check-sync-boundary (ADR-081 code-boundary ratchet)",
  command: "bun run scripts/check-sync-boundary.ts",
  timeoutMs: 5 * MINUTE,
  nice: !merge,
});
// Literal node-type comparisons (ADR-086 section 5): a `node_type == "task"` is
// false for every type that extends task, so each one is a rule a subtype falls
// out of. Like the boundary check above, most such lines land in diffs that
// test:changed routes around the scripts tier, so the push is where they are
// first seen.
await run({
  label: "check-node-type-literals (ADR-086 chain-aware type rules)",
  command: "bun run scripts/check-node-type-literals.ts",
  timeoutMs: 5 * MINUTE,
  nice: !merge,
});
// lifecycle_status reads (ADR-087 section 2): the field is read through the
// governance module's participation check and nowhere else, so a comparison in
// a diff is a surface applying its own variant of the rule. Run on the push for
// the same reason as the two checks above.
await run({
  label: "check-lifecycle-reads (ADR-087 one participation check)",
  command: "bun run scripts/check-lifecycle-reads.ts",
  timeoutMs: 5 * MINUTE,
  nice: !merge,
});

// Key prefixes (ADR-112): a field a user adds to a core type is declared in the
// schema's custom_fields and stored under its own name, so no code matches a
// key by custom:, org: or plugin: and no guidance teaches one. Run on the push
// for the same reason as the checks above.
await run({
  label: "check-key-prefixes (ADR-112 custom_fields, no key prefixes)",
  command: "bun run scripts/check-key-prefixes.ts",
  timeoutMs: 5 * MINUTE,
  nice: !merge,
});

// Effects outside the reviewed allowlist: an effect only pushes state out to a
// non-reactive system. Run on the push for the same reason as the checks above.
await run({
  label: "check-effect-allowlist (effects only drive external systems)",
  command: "bun run scripts/check-effect-allowlist.ts",
  timeoutMs: 5 * MINUTE,
  nice: !merge,
});

if (!merge) {
  console.log("\n✓ Push check passed — pushing.\n");
  process.exit(0);
}

// ── Merge gate ─────────────────────────────────────────────────────────────

// A missing nextest otherwise surfaces as a bare "command not found".
if (!existsSync(join(TOOLS_DIR, "bin", "cargo-nextest"))) {
  console.error(`\n✗ ${TOOLS_DIR}/bin/cargo-nextest is missing — run \`bun install\`, which installs it (scripts/setup-rust-tooling.ts).\n`);
  process.exit(GATE_INFRA_EXIT);
}

// Held until this process exits: registerLockRelease() covers Ctrl-C and every
// early exit, including the process.exit(1) inside run(). A merge's ticket
// queues ahead of every test:changed run's. The lock's usual degrade-and-run
// is refused here (as is the no-lock opt-out, at the top): a merge gate
// sharing the machine is exactly what the slot exists to prevent. The cap sits
// above the longest legitimate hold ahead of it (a test:changed Rust tier's
// 60-minute timeout).
const gateKind = `merge gate${parsePrs(process.argv.slice(2)).map((n) => ` #${n}`).join("")}`;
const machineSlot = await acquireGateLock({
  lockPath: MACHINE_LOCK_PATH,
  what: MACHINE_SLOT_WHAT,
  kind: gateKind,
  urgent: true,
  shared: true,
  maxWaitMs: MACHINE_SLOT_WAIT_CAP_MS,
});
if (!machineSlot.held) {
  const holder = machineSlot.lastHolder;
  console.error(formatBusyRefusal("machine slot", holder, "re-run the gate", Date.now(), holder !== null && !isPidAlive(holder.pid)));
  process.exit(GATE_INFRA_EXIT);
}
registerLockRelease(machineSlot);

// Under the machine slot, so nothing else is compiling into this target/:
// drop the incremental directories of stacks this checkout no longer builds,
// and empty deps/ once it is over its budget (gate-disk.ts), then check what
// is left. Every worktree compiles into its own target/, and the gate can need
// several gigabytes more. Running out halfway surfaces as a confusing I/O
// failure in whichever stage hit it, so it is checked before the first
// compile, with the cause named.
console.log(formatPruneResult(pruneIncremental(join(process.cwd(), "target"), GATE_INCREMENTAL)));
console.log(formatDepsResult(pruneDeps(join(process.cwd(), "target"))));
const refusal = freeSpaceRefusal(freeGiB("."), "the merge gate");
if (refusal !== null) {
  console.error(refusal);
  process.exit(GATE_INFRA_EXIT);
}

const daemonBinary = `${process.cwd()}/target/debug/${process.platform === "win32" ? "nodespaced.exe" : "nodespaced"}`;

const daemonBuild: StageSpec = {
  label: "compile nodespaced and the Tauri-seam test binary",
  command: `cargo build --bin nodespaced && cargo test -p nodespace-app-lib --test it --no-run`,
  timeoutMs: 45 * MINUTE,
};

await run(TIERS.skillInstaller);

if (seedTextOnly) {
  // A seeded skill's text alone (gate-scope.ts isSeedSkillTextOnly). What it
  // can reach: the tests of the crates that link nodespace-agent, and the
  // Tauri-seam tests below, whose daemon seeds the skills on open. What it
  // cannot, and so is not run: clippy (no code changed); the generated
  // TypeScript, shape, node types and SKILL.md checks (none reads a skill
  // seed); every other crate's tests and the app crates' unit tests (none
  // links nodespace-agent); and the frontend, browser, scripts and skill
  // package tiers (none reads a Rust crate's sources). The skill installer
  // above stays: the CLI's tests read its output.
  await run(crateTests(AGENT_CRATES, true));
  await run(daemonBuild);
  await run(crateTests(AGENT_CRATES));
} else {
  // Two lanes at once: the Rust builds, and the tiers that need no Rust build.
  // One after the other, the frontend, scripts and skill tiers (~90s) waited on
  // a compile they never read. Their tests carry no wall-clock assertions
  // (those run at release time), so sharing the cores slows them, not breaks
  // them. The skill installer above goes first because the skill tier and the
  // Rust tests both read its output.
  await Promise.all([
    (async () => {
      // First in this lane: it builds one small crate, so a Rust wire-type change
      // without its regenerated TypeScript fails here in seconds. In this lane
      // because cargo allows one build in a target directory at a time.
      await run(TIERS.typesCheck);
      // The built-in shape record: the snapshot regenerated from this build
      // against the committed one, and the change log against the difference
      // from the last release (ADR-104). Builds nodespace-core's example, so it
      // sits in this lane with the other cargo builds.
      await run(TIERS.shapeCheck);
      // Before the test binaries: clippy only checks, so a lint error fails here
      // without waiting for the full compile. In this lane because it builds in
      // the same target directory, and so under the machine slot.
      await run(TIERS.rustLint);
      await run({ label: "compile Rust test binaries", command: "bun run rust:test:build", timeoutMs: 60 * MINUTE });
      await run(daemonBuild);
      // SKILL.md drift check (generated sections vs. the CLI definitions). After
      // the daemon build so its `cargo run --example` reuses that dev-profile
      // dependency tree.
      await run({ label: "skill:check (SKILL.md drift)", command: "bun run skill:check", timeoutMs: 20 * MINUTE });
      // After the daemon build for the same reason: its example links the
      // nodespace-core that build already compiled.
      await run(TIERS.nodeTypesCheck);
    })(),
    (async () => {
      await run(TIERS.frontend);
      await run(TIERS.scripts);
      await run(TIERS.skill);
    })(),
  ]);

  await run(TIERS.rust);
  await run(TIERS.browser);
}
// --test it: the crate's integration-test binary (tests/it/), and only it. This
// crate's `src/` unit tests are in-process, need no daemon binary, and run
// headless in ~2s at full parallelism, so `rust:test` (above) runs them
// alongside every other crate's. Narrowing this step is what leaves them free
// to do that — both a bare `cargo test -p nodespace-app-lib` and `--tests` would
// additionally re-run the lib unittest target here, needlessly, under the
// =1 cap only this suite requires. (`--tests` means "every target with
// test = true", not "the tests/ directory".)
//
// --test-threads=1: every test in this suite spawns a real nodespaced
// process, which loads a real embedding model (Metal shader compilation
// included) before its socket binds — far more load-sensitive than
// in-process assertions. All of them are in one binary (tests/it/), and
// within a binary every test runs concurrently by default. `SpawnedDaemon::spawn()`
// happens BEFORE any test acquires test-support's CONNECT_MUTEX (which only
// serializes the health-wait/connect step, not the spawn itself), so without
// this flag several real daemon processes can be mid-spawn at once fully
// uncoordinated — self-inflicted CPU/GPU contention this suite creates on its
// own, made worse by whatever else is running on the machine. Tried
// --test-threads=2 first; it still reproduced the same daemon-health timeout
// under real background load, so =1 was needed, not just a higher timeout.
// Serializing daemon spawns costs almost nothing here — the suite's total
// wall-clock is dominated by the one real-inference test (~25-40s), and the
// rest are sub-second each — so =1 trades no meaningful time for real
// reliability.
// Non-model seam tests always run without holding the model lock. The
// model-loading seam tests run — and take the model lock — only when the stack
// reaches a local-agent eval suite (scripts/eval/scope.ts) or edits a
// model-loading seam test or chat-model command (scripts/gate-seam.ts).
await runSeamStages(
  { changedFiles: stackFiles, daemonBinary },
  {
    runStage: run,
    acquireModelLock: () =>
      acquireGateLock({
        lockPath: MODEL_LOCK_PATH,
        what: MODEL_SLOT_WHAT,
        kind: `${gateKind} seam model tests`,
        urgent: true,
        shared: true,
        maxWaitMs: MODEL_WAIT_CAP_MS,
      }),
    registerRelease: registerLockRelease,
    onModelLockBusy: (modelSlot) => {
      const holder = modelSlot.lastHolder;
      console.error(formatBusyRefusal("model lock", holder, "re-run the gate", Date.now(), holder !== null && !isPidAlive(holder.pid)));
      process.exit(GATE_INFRA_EXIT);
    },
    log: (message) => console.log(message),
  }
);

console.log("\n✓ Merge gate passed.\n");
