#!/usr/bin/env bun
/**
 * `bun run eval <suite> [label] [--only <id,id,...>] [--baseline <path>] [out.json]`
 *
 * Runs one agent eval suite end to end: three reps against a daemon of its own.
 * It takes the machine slot (the lock the merge gate and `test:changed` take),
 * refuses before starting when the disk is too full or the locked model is not
 * in the models folder, starts an isolated daemon, runs the suite with a purge
 * and restart between reps, and stops the daemon however the run ends. It
 * never downloads a model; the refusal names the command for the person.
 *
 * The suite's own entry point (scripts/eval/<file>.ts) and runner.ts do the
 * measuring; this script owns only the environment around them. A run limited
 * with `--only` is marked partial by the runner and is not a baseline.
 *
 * Results are graph records, not files (the decision "Eval results are graph
 * records that gate a merge"). Before the run this command reads the suite's
 * current baseline from the workspace and hands it to the suite as a file;
 * after a full run it writes the result as an `eval-run` node, a baseline with
 * `--record-baseline`, otherwise a pull request result linked to the baseline
 * it was compared with, the branch's issue and its pull request. The suite
 * itself never reaches the workspace: its daemon is the isolated one.
 */

import { spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { headIsOnMain, recordRefusal } from "./eval/baseline.ts";
import { REPO_ROOT, providerOf } from "./eval/env.ts";
import { newestResult } from "./eval/merge-check.ts";
import { changedBranchFiles, suitesForPaths, type EvalSuite } from "./eval/scope.ts";
import {
  baselineFile,
  knownFailureIds,
  commitLink,
  currentBaseline,
  currentBranch,
  currentPullRequest,
  issueIdForPrefix,
  issueIdPrefixOf,
  pullRequestUrl,
  recordRun,
  workspaceCli,
  type BaselineNode,
  type Link,
  type RunRecord,
} from "./eval/graph-results.ts";
import type { EvalResults } from "./eval/types.ts";
import { freeGiB, freeSpaceRefusal } from "./gate-disk.ts";
import {
  acquireGateLock,
  describeHolder,
  formatBusyRefusal,
  DISABLE_ENV_VAR,
  isForeignHost,
  isPidAlive,
  MACHINE_LOCK_PATH,
  MODEL_HOLD_CAP_MS,
  MODEL_LOCK_PATH,
  MODEL_SLOT_WHAT,
  MODEL_WAIT_CAP_MS,
  readHolder,
  registerLockRelease,
  type GateLock,
} from "./gate-lock.ts";

export const EVAL_RUNS = 3;
export const DEFAULT_MODEL = "gemma-4-e4b-q4km";

/** Weight file and byte size of the model each eval locks, as the catalog names them. */
export const MODEL_FILES: Record<string, { file: string; bytes: number }> = {
  "gemma-4-e4b-q4km": { file: "gemma-4-E4B-it-Q4_K_M.gguf", bytes: 5_335_289_824 },
};
export const EMBEDDING_FILE = "nomic-embed-text-v1.5.Q8_0.gguf";

/** Suite name to the entry point under scripts/eval/. */
export const SUITES: Record<EvalSuite, string> = {
  routing: "routing.ts",
  agent: "agent-matrix.ts",
  decisions: "decisions.ts",
  grounding: "grounding.ts",
  tasks: "tasks.ts",
};

/** Debug logging with the transport crates quieted, as the eval skill describes. */
export const DAEMON_RUST_LOG =
  "debug,h2=info,hyper=info,hyper_util=info,tower=info,tonic=info,tokio_util=info,rustls=info";

export interface SuitesArgs {
  listSuites: true;
  base?: string;
}

export interface EvalArgs {
  suite: EvalSuite;
  label: string;
  out?: string;
  only?: string;
  baseline?: string;
  recordBaseline?: boolean;
  /** Compare with the newest result of this pull request instead of the current baseline: the run of a pull request queued behind it. */
  onTopOf?: number;
  /** One rep, for diagnosing a partial run from its traces; only with `only`. */
  runs?: 1;
}

export function usage(): string {
  return (
    `usage: bun run eval <suite> [label] [out.json] [--only <id,id,...>] [--baseline <path>] [--record-baseline] [--on-top-of <PR#>] [--runs 1]\n` +
    `       bun run eval --suites [--base <ref>]\n` +
    `  suites: ${Object.keys(SUITES).join(", ")}\n` +
    `  --suites prints the eval suites reached by this branch's changes and exits. Each suite declares what it exercises\n` +
    `  (its fixtures and the built-in tools its scenarios name, scripts/eval/scope.ts): a change to shared guidance, the prompt or the\n` +
    `  local-agent runtime reaches every suite, and a change confined to one tool only the suites that declare it.\n` +
    `  Runs the suite ${EVAL_RUNS} reps against an isolated daemon this command starts and stops.\n` +
    `  --only runs part of a suite for iterating; the result is marked partial, not a baseline.\n` +
    `  --runs 1 is allowed only with --only: one rep, for reading traces. A full run is always ${EVAL_RUNS} reps.\n` +
    `  Rep 1 stops at the first scenario that fails and that the baseline does not list in known_failures,\n` +
    `  prints which and why, writes and records nothing, and exits 1. Reps 2 and 3 run to the end.\n` +
    `  A full run compares with the suite's current baseline in the workspace graph unless --baseline names a results file.\n` +
    `  --on-top-of <PR#> compares with that pull request's newest result of the suite and not the current baseline,\n` +
    `  for a pull request that reaches the same suite and queues behind it: the merge queue lands that one first,\n` +
    `  so its result is the baseline this one lands on.\n` +
    `  A full run is recorded in the graph: a pull request result linked to its issue and pull request,\n` +
    `  or with --record-baseline the suite's new baseline, which supersedes the one before it; HEAD must be on origin/main.\n` +
    `  A run with --only is partial and recorded nowhere.`
  );
}

/** Parse argv (without the runtime and script), or return the message to print. */
export function parseArgs(argv: string[]): EvalArgs | SuitesArgs | string {
  const rest = [...argv];
  const take = (flag: string): string | undefined | null => {
    const i = rest.indexOf(flag);
    if (i < 0) return undefined;
    const v = rest[i + 1];
    if (v === undefined || v.startsWith("--")) return null;
    rest.splice(i, 2);
    return v;
  };
  const suitesAt = rest.indexOf("--suites");
  if (suitesAt >= 0) {
    rest.splice(suitesAt, 1);
    const base = take("--base");
    if (base === null) return `a flag is missing its value\n\n${usage()}`;
    const extra = rest[0];
    if (extra !== undefined) {
      return `--suites takes no suite name or other flags (got ${extra})\n\n${usage()}`;
    }
    return { listSuites: true, ...(base !== undefined ? { base } : {}) };
  }
  const only = take("--only");
  const baseline = take("--baseline");
  const runsFlag = take("--runs");
  const onTopOfFlag = take("--on-top-of");
  const recordAt = rest.indexOf("--record-baseline");
  const recordBaseline = recordAt >= 0;
  if (recordBaseline) rest.splice(recordAt, 1);
  if (only === null || baseline === null || runsFlag === null || onTopOfFlag === null) return `a flag is missing its value\n\n${usage()}`;
  if (runsFlag !== undefined) {
    if (runsFlag !== "1") return `--runs is fixed by this command (${EVAL_RUNS} reps); only --runs 1 is allowed, with --only\n\n${usage()}`;
    if (only === undefined) return `--runs 1 is allowed only together with --only: a full run is always ${EVAL_RUNS} reps\n\n${usage()}`;
  }
  const onTopOf = onTopOfFlag === undefined ? undefined : Number(onTopOfFlag);
  if (onTopOf !== undefined && (!Number.isInteger(onTopOf) || onTopOf <= 0)) {
    return `--on-top-of takes a pull request number (got ${onTopOfFlag})\n\n${usage()}`;
  }
  const unknown = rest.find((a) => a.startsWith("--"));
  if (unknown !== undefined) {
    return unknown === "--runs" || unknown === "--between-runs"
      ? `${unknown} is fixed by this command (${EVAL_RUNS} reps, purge and restart between)\n\n${usage()}`
      : `unknown flag ${unknown}\n\n${usage()}`;
  }
  const [suite, label, out, extra] = rest;
  if (suite === undefined || !(suite in SUITES)) {
    return `${suite === undefined ? "name a suite" : `unknown suite "${suite}"`}\n\n${usage()}`;
  }
  if (extra !== undefined) return `too many arguments\n\n${usage()}`;
  if (only !== undefined && baseline !== undefined) {
    return `--only cannot be combined with --baseline: a partial run is not comparable\n\n${usage()}`;
  }
  if (onTopOf !== undefined && (only !== undefined || baseline !== undefined || recordBaseline)) {
    return `--on-top-of needs a full run compared with a pull request's result: drop --only, --baseline and --record-baseline\n\n${usage()}`;
  }
  if (recordBaseline && (only !== undefined || baseline !== undefined)) {
    return `--record-baseline needs a full run compared with the current baseline: drop --only and --baseline\n\n${usage()}`;
  }
  return {
    suite: suite as EvalSuite,
    label: label ?? `${suite}-${new Date().toISOString().slice(0, 10)}`,
    out,
    only,
    baseline,
    ...(recordBaseline ? { recordBaseline } : {}),
    ...(onTopOf !== undefined ? { onTopOf } : {}),
    ...(runsFlag === "1" ? { runs: 1 as const } : {}),
  };
}

/** The models folder the daemon resolves: NODESPACE_MODELS_DIR, else <home>/models. */
export function defaultModelsDir(env: Record<string, string | undefined> = process.env): string {
  const override = env.NODESPACE_MODELS_DIR;
  if (override !== undefined && override !== "") return resolve(override);
  const home = env.NODESPACE_HOME;
  return join(home !== undefined && home !== "" ? resolve(home) : join(homedir(), ".nodespace"), "models");
}

/** Why the locked model cannot run, or null. Names the download command; never downloads. */
export function modelRefusal(
  model: string,
  modelsDir: string,
  exists: (path: string) => boolean = existsSync,
  sizeOf: (path: string) => number = (p) => statSync(p).size,
): string | null {
  if (providerOf(model) === "openai-compat") return null;
  const entry = MODEL_FILES[model];
  const missing: string[] = [];
  if (entry !== undefined) {
    const path = join(modelsDir, entry.file);
    const fix = `run \`nodespace model load ${model}\` against your live daemon`;
    if (!exists(path)) {
      missing.push(`  ${entry.file} (the chat model ${model}) is missing: ${fix} to download it`);
    } else if (sizeOf(path) !== entry.bytes) {
      missing.push(`  ${entry.file} (the chat model ${model}) is not the expected ${entry.bytes} bytes, so it is partial or corrupt: remove it, then ${fix}`);
    }
  }
  if (!exists(join(modelsDir, EMBEDDING_FILE))) {
    missing.push(`  ${EMBEDDING_FILE} (the embedding model): run \`bun run download:models\``);
  }
  if (missing.length === 0) return null;
  return (
    `\n✗ Not in the models folder ${modelsDir}:\n${missing.join("\n")}\n` +
    `  This command never downloads a model. Download it, then run the eval again.\n`
  );
}

/** Every refusal that applies before anything starts, in order. */
export function preflightRefusals(opts: {
  model: string;
  modelsDir: string;
  free: number | null;
  binaries: { daemon: string; cli: string };
  exists?: (path: string) => boolean;
  sizeOf?: (path: string) => number;
}): string[] {
  const exists = opts.exists ?? existsSync;
  const out: string[] = [];
  const disk = freeSpaceRefusal(opts.free, "an eval run");
  if (disk !== null) out.push(disk);
  const model = modelRefusal(opts.model, opts.modelsDir, exists, opts.sizeOf);
  if (model !== null) out.push(model);
  for (const bin of [opts.binaries.daemon, opts.binaries.cli]) {
    if (!exists(bin)) {
      out.push(`\n✗ ${bin} is missing. Build it: cargo build --release -p nodespace-daemon -p nodespace-cli\n`);
    }
  }
  return out;
}

/**
 * Refusal when the machine slot is held (a merge gate's build or a
 * test:changed Rust tier), or null. An eval takes only the model lock, so it
 * would otherwise run beside that build and fail turns on CPU load.
 */
export function machineSlotRefusal(
  read: typeof readHolder = readHolder,
  alive: (pid: number) => boolean = isPidAlive,
): string | null {
  const r = read(MACHINE_LOCK_PATH);
  const busy = r.state === "forbidden" || (r.state === "held" && (isForeignHost(r.holder) || alive(r.holder.pid)));
  if (!busy) return null;
  const who = r.state === "held" ? ` by ${describeHolder(r.holder, Date.now())}` : "";
  return `The machine slot is held${who}: a merge gate or test:changed is running. An eval never runs beside a gate's build.`;
}

/** How long an eval waits for the machine slot before giving up, as the model lock's wait does. */
const MACHINE_WAIT_CAP_MS = MODEL_WAIT_CAP_MS;
const MACHINE_POLL_MS = 5_000;

/**
 * Waits until the machine slot is free, as `test:changed` does, printing who
 * holds it (when it changes, and once a minute). Returns null when it is free,
 * or the refusal when the wait passed its cap.
 */
export async function waitForMachineSlot(opts: {
  check?: () => string | null;
  sleep?: (ms: number) => Promise<void>;
  now?: () => number;
  log: (line: string) => void;
  capMs?: number;
  pollMs?: number;
}): Promise<string | null> {
  const check = opts.check ?? (() => machineSlotRefusal());
  const sleep = opts.sleep ?? ((ms: number) => new Promise<void>((r) => setTimeout(r, ms)));
  const now = opts.now ?? Date.now;
  const capMs = opts.capMs ?? MACHINE_WAIT_CAP_MS;
  const start = now();
  let lastLogged = -Infinity;
  let lastLine = "";
  for (;;) {
    const held = check();
    if (held === null) return null;
    if (now() - start >= capMs) return `\n✗ ${held} Gave up waiting after ${Math.round(capMs / 60_000)} minutes; run the eval again.\n`;
    if (held !== lastLine || now() - lastLogged >= 60_000) {
      opts.log(`Waiting for the machine slot. ${held}`);
      lastLine = held;
      lastLogged = now();
    }
    await sleep(opts.pollMs ?? MACHINE_POLL_MS);
  }
}

/** Refusal unless \`model list --json\` output shows \`model\` ready, or null. */
export function modelStatusRefusal(listJson: string, model: string): string | null {
  let status: string | null = null;
  try {
    const models = (JSON.parse(listJson) as { models?: { id: string; status?: { status?: string } }[] }).models ?? [];
    status = models.find((m) => m.id === model)?.status?.status ?? null;
  } catch {
    // An unreadable listing is refused below, as not ready.
  }
  if (status === "ready" || status === "loaded") return null;
  return (
    `the daemon reports ${model} as ${status ?? "unknown"}, not ready. ` +
    `Fix it against your live daemon with \`nodespace model load ${model}\`; this command never downloads a model.`
  );
}

export interface Daemon {
  home: string;
  socket: string;
  log: string;
}

const PID_FILE = "daemon.pid";
const KEEP_ON_PURGE = new Set([PID_FILE, "daemon.log"]);

function sleepSync(ms: number): void {
  Bun.sleepSync(ms);
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

/** Stop the daemon recorded in `home`, if any: SIGTERM, then SIGKILL after a grace period. */
export function stopDaemon(home: string): void {
  const pidFile = join(home, PID_FILE);
  if (!existsSync(pidFile)) return;
  const pid = Number(readFileSync(pidFile, "utf8").trim());
  rmSync(pidFile, { force: true });
  if (!Number.isInteger(pid) || pid <= 0 || !pidAlive(pid)) return;
  process.kill(pid, "SIGTERM");
  for (let i = 0; i < 50 && pidAlive(pid); i++) sleepSync(100);
  if (pidAlive(pid)) process.kill(pid, "SIGKILL");
}

/** Empty the scratch home (database, registry, socket) so the next rep starts from nothing. */
export function purgeHome(home: string): void {
  for (const name of readdirSync(home)) {
    if (!KEEP_ON_PURGE.has(name)) rmSync(join(home, name), { recursive: true, force: true });
  }
}

/** The `served_db_path=` the daemon logged, or null when it has not logged one. */
export function servedDbPath(log: string): string | null {
  const m = [...log.matchAll(/served_db_path=("?)([^\s"]+)\1/g)].pop();
  return m ? m[2] : null;
}

/** Refusal when the served database is not inside the scratch home. */
export function isolationRefusal(served: string | null, home: string): string | null {
  if (served === null) return `the daemon never logged served_db_path, so isolation cannot be confirmed`;
  const prefix = resolve(home) + "/";
  return resolve(served).startsWith(prefix) ? null : `the daemon serves ${served}, outside the scratch home ${home}`;
}

/** Start the isolated daemon in `home`, wait for it, confirm isolation and load the model. */
export function startDaemon(opts: {
  home: string;
  modelsDir: string;
  model: string;
  daemonBin: string;
  cliBin: string;
}): Daemon {
  const socket = join(opts.home, "daemon.sock");
  const log = join(opts.home, "daemon.log");
  const logFd = openSync(log, "a");
  const child = spawn(opts.daemonBin, [], {
    detached: true,
    stdio: ["ignore", logFd, logFd],
    env: {
      ...process.env,
      NODESPACE_HOME: opts.home,
      NODESPACED_SOCKET: socket,
      NODESPACE_MODELS_DIR: opts.modelsDir,
      RUST_LOG: DAEMON_RUST_LOG,
    },
  });
  child.unref();
  writeFileSync(join(opts.home, PID_FILE), String(child.pid));
  const deadline = Date.now() + 120_000;
  while (!existsSync(socket)) {
    if (child.pid === undefined || !pidAlive(child.pid)) throw new Error(`the daemon exited at startup; see ${log}`);
    if (Date.now() > deadline) throw new Error(`the daemon did not open ${socket} in 120s; see ${log}`);
    sleepSync(250);
  }
  const refusal = isolationRefusal(servedDbPath(readFileSync(log, "utf8")), opts.home);
  if (refusal !== null) throw new Error(refusal);
  if (providerOf(opts.model) === "native") {
    // Load only a model the daemon already reports ready: a load of anything
    // else would download it.
    const list = spawnSync(opts.cliBin, ["--socket", socket, "--json", "model", "list"], { encoding: "utf8" });
    const notReady = modelStatusRefusal(list.stdout ?? "", opts.model);
    if (notReady !== null) throw new Error(notReady);
    const r = spawnSync(opts.cliBin, ["--socket", socket, "model", "load", opts.model], { stdio: "inherit" });
    if (r.status !== 0) throw new Error(`model load ${opts.model} exited ${r.status}`);
  }
  return { home: opts.home, socket, log };
}

export interface Plan {
  args: EvalArgs;
  model: string;
  modelsDir: string;
  daemonBin: string;
  cliBin: string;
}

/** The suite's command line: the entry point with the fixed reps and the restart hook. */
export function suiteCommand(plan: Plan, home: string, baselinePath?: string, knownFailures: string[] = []): string[] {
  const cmd = [
    "bun",
    "run",
    join(REPO_ROOT, "scripts", "eval", SUITES[plan.args.suite]),
    plan.args.label,
  ];
  if (plan.args.out !== undefined) cmd.push(plan.args.out);
  const runs = plan.args.runs ?? EVAL_RUNS;
  cmd.push("--runs", String(runs));
  // A single rep has no between-reps step.
  if (runs > 1) cmd.push("--between-runs", `bun run ${join(REPO_ROOT, "scripts", "eval-run.ts")} --restart ${home}`);
  if (plan.args.only !== undefined) cmd.push("--only", plan.args.only);
  // A baseline run measures main as it is, so nothing is stopped short.
  if (!plan.args.recordBaseline) {
    cmd.push("--fail-fast");
    if (knownFailures.length > 0) cmd.push("--known-failures", knownFailures.join(","));
  }
  const baseline = plan.args.baseline ?? baselinePath;
  if (baseline !== undefined) cmd.push("--baseline", baseline);
  return cmd;
}

/** The baseline file a suite compares with, written beside the results file. */
export function baselineFilePath(out: string): string {
  return `${out}.baseline.json`;
}

/**
 * Read the suite's current baseline from the workspace and write it where the
 * suite can compare with it. A partial run and a run against a named baseline
 * file read nothing and are not recorded. A baseline is measured on main, which
 * is checked here so a refusal costs no run.
 */
export function prepareRun(
  plan: Plan,
  deps: {
    read: (suite: string) => BaselineNode | null;
    /** The newest result of pull request `pr` for `suite`; throws when it has none. */
    readOnTopOf: (suite: string, pr: number) => BaselineNode;
    write: (path: string, body: string) => void; onMain: () => boolean },
): Prepared {
  const { args } = plan;
  if (args.recordBaseline) {
    if (!deps.onMain()) throw new Error("--record-baseline needs HEAD on origin/main: a baseline is measured on main");
  }
  const baseline = args.onTopOf !== undefined ? deps.readOnTopOf(args.suite, args.onTopOf) : deps.read(args.suite);
  const knownFailures = baseline === null ? [] : knownFailureIds(baseline);
  // A partial run and a run against a named file compare with nothing, and
  // still read the baseline for the scenarios rep 1 must not stop on.
  if (args.only !== undefined || args.baseline !== undefined) return { baselinePath: null, baseline: null, knownFailures };
  const file = baseline === null ? null : baselineFile(baseline);
  if (baseline === null || file === null) return { baselinePath: null, baseline, knownFailures };
  const path = baselineFilePath(args.out ?? `/tmp/${args.suite}.json`);
  deps.write(path, JSON.stringify(file));
  return { baselinePath: path, baseline, knownFailures };
}

/** What recording a finished run reads from the repository and writes to the workspace. */
export interface RecordIo {
  onMain: () => boolean;
  commit: (sha: string) => Link;
  issueId: () => string | null;
  pullRequest: () => Link | null;
  record: (run: RunRecord) => string;
}

/** Write a finished full run to the workspace as an eval-run node; the line to print, or null. */
export function recordFinishedRun(plan: Plan, prepared: Prepared, results: EvalResults, io: RecordIo): string | null {
  const { args } = plan;
  if (args.only !== undefined || args.baseline !== undefined) return null;
  const isBaseline = args.recordBaseline === true;
  if (isBaseline) {
    const refusal = recordRefusal(results, io.onMain());
    if (refusal !== null) throw new Error(`not recording a baseline: ${refusal}`);
  }
  const id = io.record({
    suite: args.suite,
    kind: isBaseline ? "baseline" : "pull_request_result",
    results,
    commit: io.commit(results.provenance.evalCommit),
    pullRequest: isBaseline ? null : io.pullRequest(),
    issueId: isBaseline ? null : io.issueId(),
    comparedAgainst: isBaseline ? null : (prepared.baseline?.id ?? null),
    supersedes: isBaseline ? (prepared.baseline?.id ?? null) : null,
    knownFailureIssues: [],
  });
  return `[${args.suite}] recorded the ${isBaseline ? "baseline" : "pull request result"} as eval-run ${id}`;
}

/** Where a run records its scratch home, so the next run can stop a daemon a killed run left. */
export const ACTIVE_FILE = "/tmp/ns-eval-active";

/** Stop and remove the scratch home an earlier run of this command left behind, if any. */
export function reapStale(activeFile: string = ACTIVE_FILE): void {
  if (!existsSync(activeFile)) return;
  const home = readFileSync(activeFile, "utf8").trim();
  rmSync(activeFile, { force: true });
  if (home.startsWith("/tmp/ns-eval-") && existsSync(home)) {
    stopDaemon(home);
    rmSync(home, { recursive: true, force: true });
  }
}

/** The message after a run that did not complete: a retry always starts over. */
export const ABORT_NOTE =
  "\nThis run is discarded: no results were written. A retry reruns all three reps from a fresh scratch home.\n";

/** What is read from the workspace before the suite starts. */
export interface Prepared {
  /** The file the suite compares with, or null when nothing is compared. */
  baselinePath: string | null;
  /** The suite's current baseline node, or null when it has none or the run is not recorded. */
  baseline: BaselineNode | null;
  /** Scenarios the suite's current baseline lists as known failures, which rep 1 does not stop on. */
  knownFailures: string[];
}

export interface RunDeps {
  refusals: (plan: Plan) => string[];
  /** Waits while the machine slot is held, printing who holds it; a refusal when the wait gives up, else null. */
  waitForMachine: () => Promise<string | null>;
  /** A refusal while the machine slot is held, or null, without waiting: used once the model lock is held, so an eval never waits for the slot while a gate waits for the lock. */
  machineHeld: () => string | null;
  /** Stop a daemon left by this command's own earlier run. */
  reapStale: () => void;
  acquire: () => Promise<GateLock>;
  makeHome: () => string;
  start: (plan: Plan, home: string) => Daemon;
  stop: (home: string) => void;
  cleanHome: (home: string) => void;
  /** Read the suite's current baseline from the workspace; throws when it cannot be read. */
  prepare: (plan: Plan) => Prepared;
  runSuite: (cmd: string[], daemon: Daemon, plan: Plan) => Promise<number>;
  /** Write the finished run to the workspace; throws with the reason when it cannot. */
  record: (plan: Plan, prepared: Prepared) => string | null;
  log: (line: string) => void;
}

/**
 * The order is the contract: refusals first (nothing started, no lock held),
 * then the model lock, then the daemon; the daemon and the lock are released
 * however the suite ends. Returns the suite's exit code, or 2 for an unusable
 * environment, which discards the run.
 */
export async function runEvalCommand(plan: Plan, deps: RunDeps): Promise<number> {
  const refuse = async (): Promise<string[]> => {
    const own = deps.refusals(plan);
    if (own.length > 0) return own;
    const machine = await deps.waitForMachine();
    return machine === null ? [] : [machine];
  };
  const first = await refuse();
  if (first.length > 0) {
    for (const r of first) deps.log(r);
    return 2;
  }
  const slot = await deps.acquire();
  if (!slot.held && !process.env[DISABLE_ENV_VAR]) {
    const holder = slot.lastHolder;
    deps.log(formatBusyRefusal("model lock", holder, "run the eval again", Date.now(), holder !== null && !isPidAlive(holder.pid)));
    return 2;
  }
  let home: string | null = null;
  try {
    // The checks ran before the wait; a gate may have started or used the disk meanwhile.
    const machine = deps.machineHeld();
    const again = [...deps.refusals(plan), ...(machine === null ? [] : [`\n✗ ${machine} Run the eval again when it finishes.\n`])];
    if (again.length > 0) {
      for (const r of again) deps.log(r);
      return 2;
    }
    deps.reapStale();
    const prepared = deps.prepare(plan);
    home = deps.makeHome();
    const daemon = deps.start(plan, home);
    const code = await deps.runSuite(suiteCommand(plan, home, prepared.baselinePath ?? undefined, prepared.knownFailures), daemon, plan);
    if (code === 2) deps.log(ABORT_NOTE);
    // A run that failed scenarios still measured the suite and is recorded.
    if (code === 0 || code === 1) {
      try {
        const recorded = deps.record(plan, prepared);
        if (recorded !== null) deps.log(recorded);
      } catch (e) {
        deps.log(`\n✗ The run finished but was not recorded: ${e instanceof Error ? e.message : String(e)}\n  Its results file is ${plan.args.out}.\n`);
        return 2;
      }
    }
    return code;
  } catch (e) {
    deps.log(`\n✗ ${e instanceof Error ? e.message : String(e)}\n${ABORT_NOTE}`);
    return 2;
  } finally {
    if (home !== null) {
      deps.stop(home);
      deps.cleanHome(home);
    }
    slot.release();
  }
}

function realPlan(args: EvalArgs): Plan {
  const ts = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
  return {
    // The command owns the results path: it reads the file back to record the run.
    args: { ...args, out: args.out ?? `/tmp/${args.suite}-${args.label}-${ts}.json` },
    model: process.env.NS_MODEL ?? DEFAULT_MODEL,
    modelsDir: defaultModelsDir(),
    daemonBin: process.env.NSD_BIN ?? join(REPO_ROOT, "target/release/nodespaced"),
    cliBin: process.env.NS_BIN ?? join(REPO_ROOT, "target/release/nodespace"),
  };
}

async function main(): Promise<number> {
  const argv = process.argv.slice(2);
  // The hook the runner calls between reps: purge the scratch home and restart.
  if (argv[0] === "--restart") {
    const home = argv[1];
    const plan = realPlan({ suite: "routing", label: "" });
    stopDaemon(home);
    purgeHome(home);
    startDaemon({ home, modelsDir: plan.modelsDir, model: plan.model, daemonBin: plan.daemonBin, cliBin: plan.cliBin });
    return 0;
  }
  const args = parseArgs(argv);
  if (typeof args === "string") {
    console.error(args);
    return 64;
  }
  if ("listSuites" in args) {
    try {
      const suites = suitesForPaths(changedBranchFiles(args.base));
      console.log(suites.length > 0 ? suites.join("\n") : "none (no local-agent path changed)");
      return 0;
    } catch (err) {
      console.error(`\n✗ Could not determine changed files: ${err instanceof Error ? err.message : String(err)}\n`);
      return 2;
    }
  }
  const plan = realPlan(args);
  let activeHome: string | null = null;
  let activeChild: ReturnType<typeof spawn> | null = null;
  const onSignal = (sig: string) => {
    activeChild?.kill("SIGTERM");
    if (activeHome !== null) stopDaemon(activeHome);
    process.exit(128 + (sig === "SIGINT" ? 2 : 15));
  };
  process.on("SIGINT", onSignal);
  process.on("SIGTERM", onSignal);
  return runEvalCommand(plan, {
    refusals: (p) =>
      preflightRefusals({
        model: p.model,
        modelsDir: p.modelsDir,
        free: freeGiB("/tmp"),
        binaries: { daemon: p.daemonBin, cli: p.cliBin },
      }),
    waitForMachine: () => waitForMachineSlot({ log: (line) => console.error(line) }),
    machineHeld: () => machineSlotRefusal(),
    reapStale: () => reapStale(),
    acquire: async () => {
      const slot = await acquireGateLock({ lockPath: MODEL_LOCK_PATH, what: MODEL_SLOT_WHAT, kind: `eval ${plan.args.suite}`, shared: true, maxWaitMs: MODEL_WAIT_CAP_MS, quietTimeout: true });
      registerLockRelease(slot);
      return slot;
    },
    // /tmp keeps the socket path under the unix limit.
    makeHome: () => {
      const home = mkdtempSync("/tmp/ns-eval-");
      mkdirSync(home, { recursive: true });
      activeHome = home;
      writeFileSync(ACTIVE_FILE, home);
      return home;
    },
    start: (p, home) =>
      startDaemon({ home, modelsDir: p.modelsDir, model: p.model, daemonBin: p.daemonBin, cliBin: p.cliBin }),
    stop: stopDaemon,
    cleanHome: (home) => {
      rmSync(home, { recursive: true, force: true });
      rmSync(ACTIVE_FILE, { force: true });
    },
    prepare: (p) =>
      prepareRun(p, {
        read: (suite) => currentBaseline(workspaceCli, suite),
        readOnTopOf: (suite, pr) => {
          const url = pullRequestUrl(pr);
          if (url === null) throw new Error(`--on-top-of: could not find pull request #${pr}`);
          const result = newestResult(workspaceCli, suite as EvalSuite, url);
          if (typeof result === "string") throw new Error(`--on-top-of: ${result}`);
          if (result === null) throw new Error(`--on-top-of: pull request #${pr} has no ${suite} eval result; its author runs \`bun run eval ${suite}\` first`);
          return result;
        },
        write: (path, body) => writeFileSync(path, body),
        onMain: headIsOnMain,
      }),
    record: (p, prepared) => {
      if (p.args.only !== undefined || p.args.baseline !== undefined) return null;
      // A rep stopped at its first unexpected failure writes no results file:
      // nothing was measured to record.
      if (!existsSync(p.args.out ?? "")) return "\nNo results file was written, so nothing was recorded.\n";
      const results = JSON.parse(readFileSync(p.args.out ?? "", "utf8")) as EvalResults;
      return recordFinishedRun(p, prepared, results, {
        onMain: headIsOnMain,
        commit: commitLink,
        issueId: () => {
          const prefix = issueIdPrefixOf(currentBranch() ?? "");
          const id = prefix === null ? null : issueIdForPrefix(workspaceCli, prefix);
          if (id === null) console.error(`[${p.args.suite}] Warning: no issue found for branch ${currentBranch() ?? "(detached)"}, so the result links no issue.`);
          return id;
        },
        pullRequest: () => {
          const pr = currentPullRequest();
          if (pr === null) console.error(`[${p.args.suite}] Warning: no pull request found for branch ${currentBranch() ?? "(detached)"}, so the result links no pull request.`);
          return pr;
        },
        record: (run) => recordRun(workspaceCli, run),
      });
    },
    runSuite: async (cmd, daemon, p) => {
      const child = spawn(cmd[0], cmd.slice(1), {
        stdio: "inherit",
        env: {
          ...process.env,
          NS_BIN: p.cliBin,
          NODESPACED_SOCKET: daemon.socket,
          NS_LOG: daemon.log,
          NS_MODEL: p.model,
          NODESPACE_HOME: daemon.home,
          NODESPACE_MODELS_DIR: p.modelsDir,
        },
      });
      activeChild = child;
      // The model lock is held for at most MODEL_HOLD_CAP_MS, which the merge
      // gate's seam-test stage waits out; a longer run is stopped and discarded.
      let capped = false;
      const cap = setTimeout(() => {
        capped = true;
        child.kill("SIGTERM");
      }, MODEL_HOLD_CAP_MS);
      return new Promise((done) =>
        child.on("exit", (code) => {
          clearTimeout(cap);
          activeChild = null;
          if (capped) console.error("\n✗ The run passed the model lock's hold limit and was stopped.");
          done(capped ? 2 : (code ?? 1));
        }),
      );
    },
    log: (line) => console.error(line),
  });
}

if (import.meta.main) process.exit(await main());
