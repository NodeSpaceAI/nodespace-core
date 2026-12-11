/**
 * Daemon Status Service
 *
 * Single shared source of daemon readiness. Fans the signal out to:
 *   - a `connecting` grace-period flag for `AppShell`'s banner (starts true,
 *     flips false once a status is known, or after a short local timer —
 *     whichever comes first)
 *   - an `unreachable` flag for the existing "background service is not
 *     running" banner/retry button
 *   - an `incompatibleDatabase` flag for the case the daemon is down on
 *     purpose: it refused a database another version of NodeSpace created,
 *     which only moving that database aside can fix
 *   - an `upgradingDatabase` flag while the daemon upgrades a database before
 *     it serves, so the wait reads as an upgrade and not a hang
 *   - an `otherDaemon` flag for another NodeSpace daemon, outside this app's
 *     service registration, holding the socket, which the user stops before
 *     choosing Retry (ADR-084 §4.3)
 *   - a set of "on reconnect" callbacks that daemon-dependent stores
 *     (schemas, collections, children-tree) register to retry their load
 *     once the daemon transitions to healthy
 *
 * The reconnect callbacks are the shared hook every daemon-dependent store
 * can use. They complement the one-off `daemon:data-plane-ready` event
 * (`DATA_PLANE_READY_EVENT`), which app-shell.svelte uses to reload once the
 * daemon first answers a real gRPC round trip at startup.
 *
 * Readiness is pulled AND pushed, not push-only. A push-only design has its
 * own startup race: the backend emits `daemon-status` from its own setup
 * task, on its own clock, and if that emit fires before the webview has
 * registered its listener, the signal is lost with no way to recover it.
 * Pulling the current status on subscribe (via the `check_daemon_status`
 * command) closes that window, and gives the manual "Retry" affordance a
 * real path through this shared contract instead of bypassing it.
 */

import { get, writable } from 'svelte/store';
import { isTauri } from '@tauri-apps/api/core';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { createLogger } from '$lib/utils/logger';
import type { DatabaseUpgrading, IncompatibleDatabase } from '$lib/types/generated';

const log = createLogger('DaemonStatus');

/**
 * Emitted at most once per app start, with a `null` payload: after the
 * backend's post-startup socket check, and only when the daemon then answers a
 * real gRPC round trip. A reachable socket alone only proves something accepts
 * connections. Mirrors the Rust `DATA_PLANE_READY_EVENT` constant in the
 * desktop app library.
 *
 * Core-internal: this event is not part of the host API
 * (ADR-082 §3.5, §8) and is not re-exported from `$lib/extension-api`, so core
 * may rename or drop it. Extensions use `onDaemonReconnect`, which also fires
 * on the first healthy status of the session.
 */
export const DATA_PLANE_READY_EVENT = 'daemon:data-plane-ready';

/** How long to show a "connecting" banner before any status is known. */
const CONNECTING_GRACE_PERIOD_MS = 1500;

/**
 * How often to re-probe daemon health once the listener is running.
 *
 * The backend pushes `daemon-status` only from its one-shot startup task, so a
 * daemon that dies and is relaunched mid-session emits nothing — every
 * reconnect consumer would stay wedged until an app restart. A low-frequency
 * pull observes the `healthy → not_running → healthy` cycle so `applyStatus`
 * re-fires `onDaemonReconnect`. Kept slow because the only work on a steady
 * healthy poll is a cheap socket probe; the reconnect callbacks fire only on
 * the not-healthy → healthy edge, never on repeated healthy polls.
 */
const STEADY_STATE_POLL_MS = 15000;

/**
 * How often to re-probe while the daemon upgrades a database. The daemon
 * pushes nothing when the upgrade ends, and the person is waiting on it, so
 * the end is noticed within a second instead of at the next steady poll.
 */
const UPGRADE_POLL_MS = 1000;

export interface DaemonStatusState {
  /** True until the first status is known or the grace period elapses. */
  connecting: boolean;
  /** True once a `not_running` status has been observed. */
  unreachable: boolean;
  /**
   * True once an `incompatible_database` status has been observed: the daemon
   * refused its database because a different version of NodeSpace created it,
   * and stopped rather than retry. Retrying cannot help; see
   * {@link resetIncompatibleDatabase}.
   */
  incompatibleDatabase: boolean;
  /**
   * True once an `other_daemon` status has been observed: another NodeSpace
   * daemon, outside this app's service registration, holds the socket, and
   * this app's daemon could not start beside it. It stays until a retry of
   * the start finds the socket free of it; see {@link retryDaemonStart}.
   */
  otherDaemon: boolean;
  /**
   * True while an `upgrading_database` status is current: the daemon is
   * upgrading a database to this version's shape before it serves anything.
   */
  upgradingDatabase: boolean;
}

export type { DatabaseUpgrading, IncompatibleDatabase };

export interface ResetIncompatibleDatabaseResult {
  /** Where the refused database was moved to; `null` if it was already gone. */
  backupPath: string | null;
  /** Daemon status after restarting on a fresh database. */
  status: string;
}

/**
 * A source of daemon readiness, decoupled from any particular transport.
 * Production binds a Tauri source (pull via `check_daemon_status` + push via
 * the `daemon-status` event); tests can bind any other source — e.g. one
 * backed by a real headless daemon in an integration harness — without the
 * shared core caring how the status arrived.
 */
export interface DaemonStatusSource {
  /**
   * Pull the current status once. Resolves to `"healthy"`, `"starting"`,
   * `"not_running"`, `"incompatible_database"`, or `"other_daemon"`.
   */
  getCurrent(): Promise<string>;
  /** Subscribe to pushed status changes. Returns an unsubscribe function. */
  subscribe(callback: (status: string) => void): () => void;
  /**
   * Optional: probe the underlying transport for a wedged-but-healthy
   * connection and recover it in place. Resolves `true` if a wedge was found
   * and the connection was rebuilt (the caller should then re-fire reconnect
   * listeners), `false` if the connection was already live. Sources whose
   * transport cannot wedge (tests) may omit this.
   */
  probeChannel?(): Promise<boolean>;
}

const _status = writable<DaemonStatusState>({
  connecting: true,
  unreachable: false,
  incompatibleDatabase: false,
  otherDaemon: false,
  upgradingDatabase: false
});

const reconnectListeners = new Set<() => void>();

let started = false;
let lastHealthy = false;
let activeSource: DaemonStatusSource | null = null;
let steadyStatePoll: ReturnType<typeof setInterval> | null = null;
let upgradePoll: ReturnType<typeof setInterval> | null = null;
/** Guards against overlapping polls if a `getCurrent` probe runs long. */
let pollInFlight = false;
/**
 * True while {@link resetIncompatibleDatabase} or {@link retryDaemonStart} is
 * (re)starting the daemon. Statuses observed meanwhile (a poll landing while
 * the daemon is still loading reports `not_running`) describe a restart in
 * progress, not a new failure, so they are held back and the restart's own
 * final status is applied instead. Without this the banner that started it —
 * and its in-progress state — would be swapped for the generic not-running
 * banner mid-restart.
 */
let restartInFlight = false;

/**
 * Register a callback to run whenever the daemon transitions to healthy
 * (including the very first healthy status of the session). Returns an
 * unsubscribe function.
 */
export function onDaemonReconnect(callback: () => void): () => void {
  reconnectListeners.add(callback);
  return () => reconnectListeners.delete(callback);
}

export const daemonStatus = {
  subscribe: _status.subscribe
};

/** Run every registered reconnect listener once, isolating throws. */
function fireReconnectListeners(): void {
  for (const cb of reconnectListeners) {
    try {
      cb();
    } catch (err) {
      log.error('Reconnect listener threw', err);
    }
  }
}

/** Apply a status string to shared state and fan out reconnect callbacks. Transport-agnostic. */
function applyStatus(payload: string): void {
  if (restartInFlight) return;
  const healthy = payload === 'healthy';
  _status.set({
    connecting: false,
    unreachable: payload === 'not_running',
    incompatibleDatabase: payload === 'incompatible_database',
    otherDaemon: payload === 'other_daemon',
    upgradingDatabase: payload === 'upgrading_database'
  });
  followUpgrade(payload === 'upgrading_database');

  if (healthy && !lastHealthy) {
    lastHealthy = true;
    fireReconnectListeners();
  } else if (!healthy) {
    lastHealthy = false;
  }
}

/** Poll fast while an upgrade runs, and stop once it has ended. */
function followUpgrade(upgrading: boolean): void {
  if (!upgrading) {
    if (upgradePoll) {
      clearInterval(upgradePoll);
      upgradePoll = null;
    }
    return;
  }
  if (upgradePoll || !activeSource) return;
  upgradePoll = setInterval(() => {
    if (pollInFlight || !activeSource) return;
    pollInFlight = true;
    activeSource
      .getCurrent()
      .then(applyStatus)
      .catch((err) => log.warn('Daemon status poll during an upgrade failed', err))
      .finally(() => {
        pollInFlight = false;
      });
  }, UPGRADE_POLL_MS);
  (upgradePoll as unknown as { unref?: () => void })?.unref?.();
}

/** Tauri-backed source: pulls via the `check_daemon_status` command, pushes via the `daemon-status` event. */
function tauriSource(): DaemonStatusSource {
  return {
    getCurrent: () => invoke<string>('check_daemon_status'),
    probeChannel: () => invoke<boolean>('probe_and_recover_channel'),
    subscribe(callback) {
      let unlistened = false;
      let unlisten: (() => void) | null = null;
      listen<string>('daemon-status', (event) => callback(event.payload))
        .then((fn) => {
          if (unlistened) {
            fn();
          } else {
            unlisten = fn;
          }
        })
        .catch((err) => {
          log.warn('Failed to register daemon-status listener', err);
        });
      return () => {
        unlistened = true;
        unlisten?.();
      };
    }
  };
}

/**
 * Start the shared daemon-status service against a given source (defaults to
 * the Tauri-backed source). Safe to call multiple times — only the first
 * call actually starts listening. Outside Tauri the
 * default source is a no-op.
 */
export function startDaemonStatusListener(source?: DaemonStatusSource): void {
  if (started) return;
  if (!source && !isTauri()) return;
  started = true;
  activeSource = source ?? tauriSource();

  const graceTimer = setTimeout(() => {
    _status.update((s) => ({ ...s, connecting: false }));
  }, CONNECTING_GRACE_PERIOD_MS);

  activeSource.subscribe((payload) => {
    clearTimeout(graceTimer);
    applyStatus(payload);
  });

  // Pull the current status immediately so a status emitted before this
  // subscribe call (or between app launch and listener registration) is
  // not lost — the push path above still applies later transitions.
  activeSource
    .getCurrent()
    .then((payload) => {
      clearTimeout(graceTimer);
      applyStatus(payload);
    })
    .catch((err) => {
      log.warn('Failed to pull initial daemon status', err);
    });

  // Steady-state poll: keep re-probing at a low frequency so a mid-session
  // daemon restart (healthy → not_running → healthy) is observed here. The
  // backend emits `daemon-status` only from its one-shot startup task, so a
  // relaunched daemon pushes nothing; without this poll every reconnect
  // consumer (schemas, collections, children-tree, pane hydration) stays
  // wedged until an app restart.
  steadyStatePoll = setInterval(() => {
    if (pollInFlight || !activeSource) return;
    pollInFlight = true;
    const source = activeSource;
    source
      .getCurrent()
      .then(async (payload) => {
        applyStatus(payload);
        // A healthy socket does NOT prove the long-lived gRPC channel is
        // usable: it can wedge (reads/writes and the WatchNodes stream hang
        // indefinitely) while the daemon stays up and the socket probe keeps
        // reporting "healthy". Probe the real channel and, if it had to be
        // rebuilt, re-fire the reconnect listeners so panes re-fetch on the
        // fresh channel — applyStatus won't, since the daemon never left
        // "healthy" for it to observe a transition.
        if (payload === 'healthy' && source.probeChannel) {
          const recovered = await source.probeChannel();
          if (recovered) {
            log.warn('gRPC channel was wedged — rebuilt it; re-firing reconnect listeners');
            fireReconnectListeners();
          }
        }
      })
      .catch((err) => log.warn('Steady-state daemon status poll failed', err))
      .finally(() => {
        pollInFlight = false;
      });
  }, STEADY_STATE_POLL_MS);
  // Never let the poll on its own keep a runtime (or a test worker) alive.
  (steadyStatePoll as unknown as { unref?: () => void })?.unref?.();
}

/**
 * Stop the steady-state poll and reset the listener so it can be started
 * again. Production never calls this (the service lives for the whole session);
 * it exists so tests can tear the singleton down between cases.
 */
export function stopDaemonStatusListener(): void {
  if (steadyStatePoll) {
    clearInterval(steadyStatePoll);
    steadyStatePoll = null;
  }
  if (upgradePoll) {
    clearInterval(upgradePoll);
    upgradePoll = null;
  }
  pollInFlight = false;
  restartInFlight = false;
  started = false;
  lastHealthy = false;
  activeSource = null;
}

/**
 * Re-pull the current daemon status through the shared contract, so a
 * recovered daemon is detected the same way an automatic recovery would be —
 * including firing `onDaemonReconnect` listeners. For a source with no push
 * transport and no daemon to start; the app's own Retry starts the daemon
 * again instead ({@link retryDaemonStart}).
 */
export async function refreshDaemonStatus(): Promise<void> {
  if (!activeSource) return;
  const payload = await activeSource.getCurrent();
  applyStatus(payload);
}

/**
 * The database the daemon refused as incompatible, or `null` when there is no
 * standing refusal (or outside Tauri).
 */
export async function getIncompatibleDatabase(): Promise<IncompatibleDatabase | null> {
  if (!isTauri()) return null;
  return (await invoke<IncompatibleDatabase | null>('get_incompatible_database')) ?? null;
}

/**
 * The upgrade the daemon is running now, or `null` when none is (or outside
 * Tauri).
 */
export async function getDatabaseUpgrade(): Promise<DatabaseUpgrading | null> {
  if (!isTauri()) return null;
  return (await invoke<DatabaseUpgrading | null>('get_database_upgrade')) ?? null;
}

/**
 * The report of the failed upgrade the daemon recorded, for the person to copy
 * when asking for help, or `null` when the refusal is no failed upgrade.
 */
export async function getUpgradeFailureReport(): Promise<string | null> {
  if (!isTauri()) return null;
  return (await invoke<string | null>('get_upgrade_failure_report')) ?? null;
}

/**
 * Try a database upgrade that did not finish again: the daemon's record of the
 * failure is cleared and the daemon started, which runs the upgrade. The
 * database stays where it is. Applies the resulting status through the shared
 * contract and returns it.
 */
export async function retryDatabaseUpgrade(): Promise<string> {
  restartInFlight = true;
  let status: string;
  try {
    status = await invoke<string>('retry_database_upgrade');
  } finally {
    restartInFlight = false;
  }
  applyStatus(status);
  return status;
}

/**
 * Move the refused database aside (renamed beside itself with a timestamp —
 * nothing is deleted) and restart the daemon on a fresh one. Applies the
 * resulting status through the shared contract, so a healthy restart fires
 * `onDaemonReconnect` listeners exactly as any other recovery would.
 *
 * Rejects with the backend's message when nothing was moved.
 */
export async function resetIncompatibleDatabase(): Promise<ResetIncompatibleDatabaseResult> {
  restartInFlight = true;
  let result: ResetIncompatibleDatabaseResult;
  try {
    result = await invoke<ResetIncompatibleDatabaseResult>('reset_incompatible_database');
  } finally {
    restartInFlight = false;
  }
  applyStatus(result.status);
  return result;
}

/**
 * The extension ids the other daemon holding the socket reported,
 * comma-separated (empty when it reported none), or `null` when there is none
 * on record (or outside Tauri).
 */
export async function getOtherDaemon(): Promise<string | null> {
  if (!isTauri()) return null;
  return (await invoke<string | null>('get_other_daemon')) ?? null;
}

/**
 * Start this app's daemon again: the Retry of the not-running banner, and of
 * the other-daemon notice once the user has stopped the daemon that held the
 * socket. Applies the resulting status through the shared
 * contract, so a healthy start fires `onDaemonReconnect` listeners exactly as
 * any other recovery would, and returns it. A source with no Tauri behind it
 * (the harness) has no daemon to start, so it re-reads the
 * status instead and returns the one now current.
 */
export async function retryDaemonStart(): Promise<string> {
  if (!isTauri()) {
    await refreshDaemonStatus();
    return get(daemonStatus).unreachable ? 'not_running' : 'healthy';
  }
  restartInFlight = true;
  let status: string;
  try {
    status = await invoke<string>('retry_daemon_start');
  } finally {
    restartInFlight = false;
  }
  applyStatus(status);
  return status;
}

/**
 * Whether the machine-wide service registration under this app's label runs
 * another product's daemon, which only that product's uninstaller can remove.
 * False outside Tauri.
 */
export async function getForeignMachineWideRegistration(): Promise<boolean> {
  if (!isTauri()) return false;
  return await invoke<boolean>('foreign_machine_wide_registration');
}
