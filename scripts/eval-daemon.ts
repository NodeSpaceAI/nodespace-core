#!/usr/bin/env bun
/**
 * `bun run eval:daemon <suite>`
 *
 * Starts the isolated daemon an eval suite runs against and leaves it running,
 * so a prompt or skill wording can be tried with `bun run chat ask` before any
 * eval. It does what `bun run eval` does before the first scenario, and stops
 * where the scenarios would start: it takes the model lock, starts a daemon with
 * its own database, loads the locked model, seeds the suite's records, waits
 * until the seeded records and the skills are indexed, prints the socket and the
 * `chat ask` line to use, and runs until it is stopped (Ctrl-C or SIGTERM).
 * It then stops the daemon, removes its scratch home and releases the lock.
 *
 * Every group of the suite is seeded once, so the workspace holds what any
 * scenario of the suite reads. A suite whose scenarios seed conflicting state
 * (agent) shows the union; check a scenario's own seed in its fixture.
 */

import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { REPO_ROOT, readEnv, type EvalEnv } from "./eval/env.ts";
import { awaitSeededIndex, awaitSkillIndex } from "./eval/preflight.ts";
import type { EvalFixture } from "./eval/types.ts";
import type { EvalSuite } from "./eval/scope.ts";
import {
  ACTIVE_FILE,
  DEFAULT_MODEL,
  SUITES,
  defaultModelsDir,
  machineSlotRefusal,
  preflightRefusals,
  reapStale,
  startDaemon,
  stopDaemon,
  type Daemon,
} from "./eval-run.ts";
import { freeGiB } from "./gate-disk.ts";
import {
  DISABLE_ENV_VAR,
  MODEL_LOCK_PATH,
  MODEL_SLOT_WHAT,
  MODEL_WAIT_CAP_MS,
  acquireGateLock,
  formatBusyRefusal,
  isPidAlive,
  registerLockRelease,
  type GateLock,
} from "./gate-lock.ts";

export function usage(): string {
  return (
    `usage: bun run eval:daemon <suite>\n` +
    `  suites: ${Object.keys(SUITES).join(", ")}\n` +
    `  Starts an isolated daemon seeded like the suite's eval, waits until it is ready,\n` +
    `  prints the socket and the \`bun run chat ask\` line, and runs until stopped.\n` +
    `  It holds the machine's model lock like \`bun run eval\` and releases it on exit.`
  );
}

/** The suite named by argv (without the runtime and script), or the message to print. */
export function parseArgs(argv: string[]): EvalSuite | string {
  if (argv.length !== 1) return usage();
  const suite = argv[0];
  return Object.hasOwn(SUITES, suite) ? (suite) : `unknown suite ${JSON.stringify(suite)}\n${usage()}`;
}

/** The lines that tell the person how to use the daemon. */
export function readyLines(suite: string, daemon: Daemon, cliBin: string, model: string): string[] {
  return [
    `[eval:daemon] ${suite} daemon ready (model ${model}, seeded, skills indexed)`,
    `  socket: ${daemon.socket}`,
    `  log:    ${daemon.log}`,
    `  try:    NODESPACE_SOCKET=${daemon.socket} NODESPACED_SOCKET=${daemon.socket} NS_BIN=${cliBin} NS_LOG=${daemon.log} bun run chat ask "<prompt>"`,
    `  Ctrl-C stops the daemon and releases the model lock.`,
  ];
}

export interface DaemonDeps {
  refusals: () => string[];
  reapStale: () => void;
  acquire: () => Promise<GateLock>;
  makeHome: () => string;
  start: (home: string) => Daemon;
  /** Seed the suite and wait until what was seeded and the skills are indexed. */
  seed: (daemon: Daemon) => void;
  stop: (home: string) => void;
  cleanHome: (home: string) => void;
  /** Resolves when the person stops the daemon. */
  untilStopped: () => Promise<void>;
  log: (line: string) => void;
}

/** The order is the contract of `bun run eval`: refusals, the model lock, the daemon; all released on any exit. */
export async function runDaemonCommand(suite: string, cliBin: string, model: string, deps: DaemonDeps): Promise<number> {
  const first = deps.refusals();
  if (first.length > 0) {
    for (const r of first) deps.log(r);
    return 2;
  }
  const slot = await deps.acquire();
  if (!slot.held && !process.env[DISABLE_ENV_VAR]) {
    const holder = slot.lastHolder;
    deps.log(formatBusyRefusal("model lock", holder, "run eval:daemon again", Date.now(), holder !== null && !isPidAlive(holder.pid)));
    return 2;
  }
  let home: string | null = null;
  try {
    const again = deps.refusals();
    if (again.length > 0) {
      for (const r of again) deps.log(r);
      return 2;
    }
    deps.reapStale();
    home = deps.makeHome();
    const daemon = deps.start(home);
    deps.seed(daemon);
    for (const line of readyLines(suite, daemon, cliBin, model)) deps.log(line);
    await deps.untilStopped();
    return 0;
  } catch (e) {
    deps.log(`\n✗ ${e instanceof Error ? e.message : String(e)}\n`);
    return 2;
  } finally {
    if (home !== null) {
      deps.stop(home);
      deps.cleanHome(home);
    }
    slot.release();
  }
}

async function main(): Promise<number> {
  const parsed = parseArgs(process.argv.slice(2));
  if (!(parsed in SUITES)) {
    console.error(parsed);
    return 64;
  }
  const suite = parsed as EvalSuite;
  const model = process.env.NS_MODEL ?? DEFAULT_MODEL;
  const modelsDir = defaultModelsDir();
  const daemonBin = process.env.NSD_BIN ?? join(REPO_ROOT, "target/release/nodespaced");
  const cliBin = process.env.NS_BIN ?? join(REPO_ROOT, "target/release/nodespace");
  // Loaded after the usage check, so a usage error costs no fixture load.
  const fixturePath = join(REPO_ROOT, "scripts", "eval", "fixtures", SUITES[suite]);
  const fixture = ((await import(fixturePath)) as { default: EvalFixture }).default;
  let activeHome: string | null = null;
  let stop: () => void = () => {};
  const stopped = new Promise<void>((resolve) => {
    stop = resolve;
  });
  process.on("SIGINT", stop);
  process.on("SIGTERM", stop);
  return runDaemonCommand(suite, cliBin, model, {
    refusals: () => {
      const machine = machineSlotRefusal();
      return [
        ...preflightRefusals({ model, modelsDir, free: freeGiB("/tmp"), binaries: { daemon: daemonBin, cli: cliBin } }),
        ...(machine === null ? [] : [machine]),
      ];
    },
    reapStale: () => reapStale(),
    acquire: async () => {
      const slot = await acquireGateLock({ lockPath: MODEL_LOCK_PATH, what: MODEL_SLOT_WHAT, kind: `eval:daemon ${suite}`, shared: true, maxWaitMs: MODEL_WAIT_CAP_MS, quietTimeout: true });
      registerLockRelease(slot);
      return slot;
    },
    makeHome: () => {
      const home = mkdtempSync("/tmp/ns-eval-");
      mkdirSync(home, { recursive: true });
      activeHome = home;
      writeFileSync(ACTIVE_FILE, home);
      return home;
    },
    start: (home) => startDaemon({ home, modelsDir, model, daemonBin, cliBin }),
    seed: (daemon) => {
      const env: EvalEnv = { ...readEnv(), nsBin: cliBin, socket: daemon.socket, log: daemon.log, model };
      const seeded: string[] = [];
      for (const group of fixture.groups) seeded.push(...(fixture.seedGroup?.(env, group) ?? []));
      awaitSeededIndex(env, seeded);
      awaitSkillIndex(env);
    },
    stop: stopDaemon,
    cleanHome: (home) => {
      rmSync(home, { recursive: true, force: true });
      rmSync(ACTIVE_FILE, { force: true });
      activeHome = null;
    },
    untilStopped: () => stopped,
    log: (line) => console.error(line),
  }).finally(() => {
    if (activeHome !== null) stopDaemon(activeHome);
  });
}

if (import.meta.main) process.exit(await main());
