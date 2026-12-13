/**
 * The persistence coordinator of the node store: the daemon gets at most one write per node
 * at a time. A write that arrives while one is in flight queues behind it, a content edit
 * waits out a debounce and a newer one replaces it, and a write can wait on another node's
 * write. It holds no node data, so it imports nothing from the data or eviction modules
 * ([The node store keeps confirmed and pending state apart](nodespace://fe3566ae-281c-494c-b5bd-ae77dc03c6e1)).
 */

import { createLogger } from '$lib/utils/logger';
import { stampChange } from './event-catch-up';

interface PendingOperation {
  nodeId: string;
  operation: () => Promise<void>;
  timeoutId: ReturnType<typeof setTimeout>;
  promise: Promise<void>;
  resolve: () => void;
  reject: (error: Error) => void;
  /** Still waiting on its debounce timer (not yet started). */
  debounced: boolean;
  /** See `PersistOptions.collapseKey`. */
  collapseKey?: string;
}

const coordLog = createLogger('PersistenceCoordinator');

export interface PersistOptions {
  mode: 'immediate' | 'debounce';
  dependencies?: Array<string | (() => Promise<void>)>;
  /**
   * Which later writes may replace this one while it waits (behind an
   * in-flight write, or on its debounce timer).
   *
   * Omitted: the write re-reads everything it sends at execution time, so any
   * later write may replace it — the keystroke collapse. With a key, only a
   * later write with the same key replaces it; any other write is kept and runs
   * after it, in order. A write carrying changes no later write will re-send
   * gives itself a key no other write shares.
   */
  collapseKey?: string;
}

/** Pending operation to run after current execution completes */
interface QueuedOperation {
  operation: () => Promise<void>;
  options: PersistOptions;
  /** Persistence sequence of the `persist()` call that queued it. */
  sequence: number;
  resolve: () => void;
  reject: (error: Error) => void;
  /** The queued write's own completion promise, settled by resolve/reject above. */
  promise: Promise<void>;
}

// Exported so tests can exercise the coordinator's supersede/settlement
// behavior directly, without going through SharedNodeStore's full update
// pipeline (backend RPC mocking, node-store bookkeeping, etc.).
export class SimplePersistenceCoordinator {
  private static instance: SimplePersistenceCoordinator | null = null;
  private pendingOperations = new Map<string, PendingOperation>();
  // In-flight operations, with the persistence sequence of the `persist()`
  // call each one belongs to (see `executingSequence()`).
  private executingOperations = new Map<string, number>();
  // Writes waiting, in order, for the node's in-flight write to finish. A new
  // write replaces the last one unless that one's collapse key forbids it (see
  // `PersistOptions.collapseKey`), so a DELETE isn't overwritten by an UPDATE
  // re-run and a burst of keystrokes still collapses to the latest edit.
  private queuedOperations = new Map<string, QueuedOperation[]>();
  private readonly DEBOUNCE_MS = 500;
  private operationCounter = 0; // For tracking operation IDs

  // Private: enforces the singleton. Exporting the class (for direct testing)
  // would otherwise let external code `new` a second, uncoordinated instance
  // whose maps are disjoint from the real one — defeating the per-node
  // serial-writer guarantee. Always go through getInstance()/resetInstance().
  private constructor() {}

  static getInstance(): SimplePersistenceCoordinator {
    if (!SimplePersistenceCoordinator.instance) {
      SimplePersistenceCoordinator.instance = new SimplePersistenceCoordinator();
    }
    return SimplePersistenceCoordinator.instance;
  }

  /**
   * Audited for the same defect class `cancelPending()` and the queued-
   * operation overwrite had before they were fixed to settle a superseded
   * write's promise before dropping it (see `OperationCancelledError`
   * usage above): this drops the whole singleton — including any
   * outstanding `pendingOperations`/`queuedOperations` entries and their
   * live `setTimeout` timers — without settling their promises at all.
   * Left as-is rather than applying the same fix here: every call site of
   * `resetInstance()` (this one and `SharedNodeStore.resetInstance()`,
   * which delegates to it) is test setup/teardown only — no production
   * code path calls it. A caller awaiting a `persist()` handle across a
   * `resetInstance()` call only happens today in a test that's actively
   * tearing down its own fixture, where an unsettled promise is
   * consequence-free (the test process/module state resets right after).
   * If a real (non-test) call path is ever added, apply the same
   * settle-before-drop fix used elsewhere in this class first.
   */
  static resetInstance(): void {
    SimplePersistenceCoordinator.instance = null;
  }

  /**
   * The persistence sequence: the number of the latest `persist()` call. Every
   * write registered so far has a sequence at or below it.
   */
  sequence(): number {
    return this.operationCounter;
  }

  /**
   * Persistence sequence of the write executing for `nodeId`, or undefined
   * when none is. A write's closure reads this for its own sequence.
   */
  executingSequence(nodeId: string): number | undefined {
    return this.executingOperations.get(nodeId);
  }

  persist(
    nodeId: string,
    operation: () => Promise<void>,
    options: PersistOptions = { mode: 'debounce' }
  ): { promise: Promise<void> } {
    const opId = ++this.operationCounter;
    const shortNodeId = nodeId.substring(0, 8);

    // Check if an operation is currently executing for this node
    const isExecuting = this.executingOperations.has(nodeId);
    const hasPending = this.pendingOperations.has(nodeId);

    coordLog.debug(
      `[op#${opId}] persist() called for ${shortNodeId}: mode=${options.mode}, ` +
        `hasPending=${hasPending}, isExecuting=${isExecuting}`
    );

    // If an operation is already executing for this node, queue the new
    // operation behind it. It runs immediately after the in-flight write's
    // version confirmation lands (see the `finally` block below) — never
    // re-debounced, never re-fired per RPC round-trip. This makes a
    // conflict-with-self structurally impossible: the queued closure always
    // re-reads the version only after the prior write's `localNode.version`
    // write-back has happened.
    if (isExecuting) {
      // The new operation replaces the last queued one when that one allows
      // it (see `PersistOptions.collapseKey`): a burst of keystrokes collapses
      // to the single latest edit, while a write carrying changes of its own
      // is kept and runs first.
      //
      // CRITICAL: Reject a replaced entry's promise before dropping it.
      // Without this, a burst of keystrokes during an in-flight write leaves
      // one never-settled promise per superseded queued edit — mirrors
      // clearQueued's settlement rule.
      const queue = this.queuedOperations.get(nodeId) ?? [];
      const last = queue[queue.length - 1];
      if (last && canReplace(last.options.collapseKey, options.collapseKey)) {
        queue.pop();
        last.reject(new OperationCancelledError('Superseded by a newer write'));
      }
      let queuedResolve: () => void = () => {};
      let queuedReject: (error: Error) => void = () => {};
      const queuedPromise = new Promise<void>((res, rej) => {
        queuedResolve = res;
        queuedReject = rej;
      });
      queue.push({
        operation,
        options,
        sequence: opId,
        resolve: queuedResolve,
        reject: queuedReject,
        promise: queuedPromise
      });
      this.queuedOperations.set(nodeId, queue);
      // Also register a pendingOperations placeholder so flush/wait helpers
      // (which only look at pendingOperations) see this node as outstanding
      // even though its write is queued behind an in-flight RPC rather
      // than sitting on a debounce timer. Its promise is the LAST queued
      // write's, which settles only after every earlier one has run.
      // `operation()` here does NOT force early execution — it just resolves
      // once the coordinator's own finally-chain runs the queued write after
      // confirmation lands. resolve/reject below are dead no-ops: real
      // settlement flows through `promise` (== queuedPromise), settled via
      // the queued entry's resolve/reject.
      this.pendingOperations.set(nodeId, {
        nodeId,
        operation: () => queuedPromise,
        resolve: () => {},
        reject: () => {},
        promise: queuedPromise,
        timeoutId: setTimeout(() => {}, 0),
        debounced: false
      });
      coordLog.debug(
        `[op#${opId}] operation already executing for ${shortNodeId}, queued behind it (mode=${options.mode}, queued=${queue.length})`
      );
      return { promise: queuedPromise };
    }

    // An immediate write must not discard a debounced write still waiting on
    // its timer (typically a content edit): each captures only its own
    // changes, so cancelling it would lose the typed text. Nor may a write
    // discard a debounced one its collapse key protects. Start the debounced
    // write now instead; this write then queues behind it through the
    // executing branch above, so both reach the server in order. A debounced
    // write replacing another debounced write is the intended keystroke
    // collapse and still cancels below.
    const waiting = this.pendingOperations.get(nodeId);
    if (
      waiting?.debounced &&
      (options.mode === 'immediate' || !canReplace(waiting.collapseKey, options.collapseKey))
    ) {
      coordLog.debug(
        `[op#${opId}] promoting pending debounced write for ${shortNodeId} ahead of an immediate write`
      );
      clearTimeout(waiting.timeoutId);
      waiting.debounced = false;
      void waiting.operation();
      return this.persist(nodeId, operation, options);
    }

    // Cancel existing pending operation for this node (only if not executing)
    this.cancelPending(nodeId, opId);

    let resolve: () => void = () => {};
    let reject: (error: Error) => void = () => {};
    const promise = new Promise<void>((res, rej) => {
      resolve = res;
      reject = rej;
    });

    const runOperation = async (
      op: () => Promise<void>,
      deps: Array<string | (() => Promise<void>)> | undefined,
      sequence: number,
      onDone: () => void,
      onError: (error: Error) => void
    ) => {
      // Mark as executing
      this.executingOperations.set(nodeId, sequence);
      coordLog.debug(`[op#${opId}] executeOperation() starting for ${shortNodeId}`);

      try {
        // Wait for dependencies if any
        if (deps) {
          for (const dep of deps) {
            try {
              if (typeof dep === 'function') {
                await dep();
              } else {
                // Wait for dependent node to finish
                const pending = this.pendingOperations.get(dep);
                if (pending) {
                  await pending.promise;
                }
              }
            } catch (depError) {
              // The dependency (another node's persist operation, or this
              // lambda dependency itself) failed or was cancelled — this
              // operation's own `op()` below never even got a chance to
              // run. Wrap it so every `.catch` site downstream can tell
              // that apart from being personally cancelled — see
              // `DependencyFailedError`'s doc comment for why that
              // distinction matters (a raw propagated
              // `OperationCancelledError` here would otherwise be
              // misclassified by every `.catch(err => err instanceof
              // OperationCancelledError ...)` site as "expected, ignore
              // it," silently eating this write with nothing left to
              // retry it).
              const cause = depError instanceof Error ? depError : new Error(String(depError));
              throw new DependencyFailedError(
                typeof dep === 'function' ? '<function dependency>' : dep,
                cause
              );
            }
          }
        }

        await op();
        // The daemon sends this window no event for its own writes, so a tree
        // read in flight learns of one here and leaves the node's data as this
        // write left it. Writes that change an edge stamp it themselves.
        stampChange('node', nodeId);
        coordLog.debug(`[op#${opId}] executeOperation() completed for ${shortNodeId}`);
        onDone();
      } catch (error) {
        const err = error instanceof Error ? error : new Error(String(error));
        coordLog.debug(`[op#${opId}] executeOperation() failed for ${shortNodeId}: ${err}`);
        onError(err);
      } finally {
        this.pendingOperations.delete(nodeId);

        // Check for a queued operation BEFORE handing over or clearing
        // executingOperations so that hasPending() returns true with no gap.
        // A WatchNodes setNode arriving between "execution done" and "queued
        // op taking over" would otherwise see hasPending=false and clobber the
        // optimistic store.
        const queue = this.queuedOperations.get(nodeId);
        const queued = queue?.shift();
        if (queue && queued) {
          if (queue.length === 0) this.queuedOperations.delete(nodeId);
          // Re-register in pendingOperations immediately so hasPending() stays
          // true until the queued write actually starts below. `promise` is
          // the LAST queued write's completion promise (already registered at
          // queue time) so waitForPersistence()/flush callers awaiting
          // `pending.promise` block until every queued write has run, not
          // resolve prematurely.
          // resolve/reject below are dead no-ops: real settlement flows
          // through each queued write's own promise, settled via
          // runOperation's onDone/onError, which are queued.resolve/reject.
          this.pendingOperations.set(nodeId, {
            nodeId,
            operation: () =>
              runOperation(
                queued.operation,
                queued.options.dependencies,
                queued.sequence,
                queued.resolve,
                queued.reject
              ),
            resolve: () => {},
            reject: () => {},
            promise: (queue[queue.length - 1] ?? queued).promise,
            timeoutId: setTimeout(() => {}, 0),
            debounced: false
          });
          coordLog.debug(
            `[op#${opId}] queued operation taking over for ${shortNodeId} (mode=${queued.options.mode})`
          );
        }

        if (queued) {
          // Hand the executing marker straight to the queued write rather than
          // clearing it until that write starts a microtask later. A
          // `persist()` running in between (e.g. code awaiting this write's
          // promise) would otherwise see the node idle, cancel the placeholder
          // above and start a second write alongside the queued one. With the
          // marker held, it queues behind the queued write instead.
          this.executingOperations.set(nodeId, queued.sequence);
          // Run the queued write now that this write's version confirmation
          // has landed — deferred via microtask (not setTimeout/debounce) to
          // avoid unbounded stack growth while still running as soon as
          // possible after confirmation, never re-debounced.
          void Promise.resolve().then(() => {
            void runOperation(
              queued.operation,
              queued.options.dependencies,
              queued.sequence,
              queued.resolve,
              queued.reject
            );
          });
        } else {
          this.executingOperations.delete(nodeId);
        }
      }
    };

    const executeOperation = () =>
      runOperation(operation, options.dependencies, opId, resolve, reject);

    if (options.mode === 'immediate') {
      coordLog.debug(`[op#${opId}] scheduling IMMEDIATE for ${shortNodeId}`);
      const pending: PendingOperation = {
        nodeId,
        // Store the wrapper that tracks executingOperations, not the raw operation
        // This ensures flushAndWaitForNodes() properly tracks execution state
        operation: executeOperation,
        timeoutId: setTimeout(() => {}, 0),
        debounced: false,
        collapseKey: options.collapseKey,
        promise,
        resolve,
        reject
      };
      this.pendingOperations.set(nodeId, pending);
      executeOperation();
    } else {
      coordLog.debug(
        `[op#${opId}] scheduling DEBOUNCED (${this.DEBOUNCE_MS}ms) for ${shortNodeId}`
      );
      const timeoutId = setTimeout(executeOperation, this.DEBOUNCE_MS);
      const pending: PendingOperation = {
        nodeId,
        // Store the wrapper that tracks executingOperations, not the raw operation
        // This ensures flushAndWaitForNodes() properly tracks execution state
        operation: executeOperation,
        timeoutId,
        promise,
        resolve,
        reject,
        debounced: true,
        collapseKey: options.collapseKey
      };
      this.pendingOperations.set(nodeId, pending);
    }

    return { promise };
  }

  cancelPending(nodeId: string, opId?: number): void {
    const pending = this.pendingOperations.get(nodeId);
    if (pending) {
      const shortNodeId = nodeId.substring(0, 8);
      const isExecuting = this.executingOperations.has(nodeId);
      coordLog.debug(
        `[op#${opId ?? '?'}] cancelPending() for ${shortNodeId}: ` +
          `isExecuting=${isExecuting} (cancel ${isExecuting ? 'INEFFECTIVE' : 'effective'})`
      );
      clearTimeout(pending.timeoutId);
      if (!isExecuting) {
        // Settle the superseded write's promise before dropping the entry —
        // mirrors clearQueued's rule. Without this, a debounced write
        // cancelled by a newer one (e.g. via a fresh persist() call or
        // startBatch()) leaves pending.promise unsettled forever.
        //
        // Only when NOT executing: while a write is in flight, this entry's
        // resolve/reject either belong to that real RPC (settling here would
        // report a false "cancelled" to any awaiter, then get silently
        // no-op'd when the real outcome lands — masking a genuine failure)
        // or are the dead no-op placeholder for a write collapsed behind it
        // (its real promise lives in queuedOperations, untouched here, and
        // still runs and settles normally once the in-flight write's finally
        // block dispatches it). Either way, settling is a no-op or a lie —
        // leave it to the real completion path.
        pending.reject(new OperationCancelledError('Superseded by a newer write'));
      }
      this.pendingOperations.delete(nodeId);
    }
  }

  /**
   * Clear any queued operation for a node (e.g., after OCC conflict to prevent stale retries)
   *
   * CRITICAL: Must settle the queued op's promise and drop its pendingOperations
   * placeholder here. Both were registered at queue time (see `persist()`), and
   * without this, discarding the queue entry mid-flight leaves that promise
   * unsettled forever and hasPending(nodeId) stuck `true` — silently blocking
   * database broadcasts for this node and hanging any flush/wait call on it.
   */
  clearQueued(nodeId: string): void {
    const queue = this.queuedOperations.get(nodeId);
    if (queue) {
      coordLog.debug(
        `Cleared ${queue.length} queued operation(s) for ${nodeId.substring(0, 8)} (OCC conflict)`
      );
      this.queuedOperations.delete(nodeId);
      for (const queued of queue) {
        queued.reject(
          new OperationCancelledError('Queued write cancelled: prior write hit an OCC conflict')
        );
      }
      const pending = this.pendingOperations.get(nodeId);
      if (pending && queue.some((queued) => queued.promise === pending.promise)) {
        this.pendingOperations.delete(nodeId);
      }
    }
  }

  isPending(nodeId: string): boolean {
    return this.pendingOperations.has(nodeId);
  }

  isExecuting(nodeId: string): boolean {
    return this.executingOperations.has(nodeId);
  }

  /**
   * True only when a genuinely different write is queued behind this
   * node's currently-executing one (see `persist()`'s `isExecuting` branch).
   * Unlike `isPending`/`isExecuting`/`hasPending`, this is never true purely
   * because of an operation's OWN bookkeeping — a write is never routed
   * through the `isExecuting` queueing branch for itself, only a second,
   * later `persist()` call for the same node arriving while it runs. Callers
   * that need to distinguish "something else is genuinely queued" from "I'm
   * reading my own not-yet-cleared state" (e.g. an OCC-conflict handler
   * deciding whether a fallback resync is safe to apply) must use this
   * instead of `hasPending()`/`isPending()`/`isExecuting()`, and must read it
   * BEFORE calling `clearQueued()`, which erases the evidence this checks.
   */
  isQueued(nodeId: string): boolean {
    return this.queuedOperations.has(nodeId);
  }

  /**
   * Flush all pending operations immediately.
   * Used on window close to prevent data loss.
   *
   * @returns Promise that resolves when all pending operations complete or timeout
   */
  async flushPending(): Promise<void> {
    await this.flushAndWaitForNodes(Array.from(this.pendingOperations.keys()));
  }

  /**
   * Wait for the given nodes' pending writes to settle without starting any
   * debounced write early. See `settleNode` for how a replaced queued write
   * is followed to its replacement.
   *
   * @returns Set of node IDs that failed to persist or timed out
   */
  async waitForPersistence(nodeIds: string[], timeoutMs = 5000): Promise<Set<string>> {
    return this.settleNodes(nodeIds, timeoutMs, false);
  }

  /**
   * Flush specific pending operations immediately and wait for completion.
   *
   * Unlike waitForPersistence, which waits out a debounced write's timer,
   * this method starts debounced operations that haven't started yet.
   *
   * Use this when you need to ensure specific nodes are fully persisted
   * before performing dependent operations (e.g., moveNode that references them).
   *
   * @param nodeIds - Node IDs to flush and wait for
   * @param timeoutMs - Timeout in milliseconds (default 5000)
   * @returns Set of node IDs that failed to persist
   */
  async flushAndWaitForNodes(nodeIds: string[], timeoutMs = 5000): Promise<Set<string>> {
    return this.settleNodes(nodeIds, timeoutMs, true);
  }

  private async settleNodes(
    nodeIds: string[],
    timeoutMs: number,
    startDebounced: boolean
  ): Promise<Set<string>> {
    const failed = new Set<string>();
    let timeoutId: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<'timeout'>((resolve) => {
      timeoutId = setTimeout(() => resolve('timeout'), timeoutMs);
    });

    await Promise.all(
      nodeIds.map(async (nodeId) => {
        if (!(await this.settleNode(nodeId, timeout, startDebounced))) failed.add(nodeId);
      })
    );
    clearTimeout(timeoutId);
    return failed;
  }

  /**
   * Wait for `nodeId`'s pending entry to settle, first starting its debounced
   * write if `startDebounced` is set and it is still waiting. Returns false on
   * failure or timeout.
   *
   * A queued write replaced during the wait rejects with
   * `OperationCancelledError` while the node's in-flight write and the write
   * that replaced it are still running. The entry is looked up again after
   * every cancellation, so the wait follows the replacement instead of
   * resolving early. A cancellation that leaves nothing pending dropped the
   * write outright (e.g. `clearQueued()` after an OCC conflict), so it counts
   * as a failure.
   *
   * Only a debounced write that has not started is run here. Every other
   * entry is already running, or is the placeholder for a queued write that
   * the in-flight write's `finally` block starts itself; running that one
   * here too would execute it twice. The entry is never deleted here either:
   * `runOperation`'s `finally` owns that, and a delete from here could remove
   * the placeholder it registers for the next queued write.
   */
  private async settleNode(
    nodeId: string,
    timeout: Promise<'timeout'>,
    startDebounced: boolean
  ): Promise<boolean> {
    let pending = this.pendingOperations.get(nodeId);
    while (pending) {
      if (startDebounced && pending.debounced && !this.executingOperations.has(nodeId)) {
        clearTimeout(pending.timeoutId);
        pending.debounced = false;
        void pending.operation();
      }
      try {
        const outcome = await Promise.race([pending.promise.then(() => 'done' as const), timeout]);
        return outcome === 'done';
      } catch (error) {
        if (!(error instanceof OperationCancelledError)) return false;
        // A replaced write leaves its replacement registered. No entry means
        // the write was dropped; the same entry means nothing replaced it,
        // and waiting on its rejected promise again would spin forever.
        const next = this.pendingOperations.get(nodeId);
        if (!next || next === pending) return false;
        pending = next;
      }
    }
    // Nothing was pending, so there was nothing to wait for.
    return true;
  }

  getMetrics(): { pendingOperations: number } {
    return { pendingOperations: this.pendingOperations.size };
  }

  /**
   * Returns true when a persistence operation for this node is either
   * pending (debounced and not yet fired), executing (in-flight RPC), or
   * queued behind an executing one. Used by `SharedNodeStore.setNode()` to
   * recognise "the user has unsaved local changes for this node" and skip
   * a daemon-broadcast apply that would otherwise clobber them.
   */
  hasPending(nodeId: string): boolean {
    return (
      this.pendingOperations.has(nodeId) ||
      this.executingOperations.has(nodeId) ||
      this.queuedOperations.has(nodeId)
    );
  }

  /**
   * Flush ALL pending operations immediately and wait for completion.
   *
   * This is more aggressive than flushAndWaitForNodes - it ensures the entire
   * pending operation queue is cleared before proceeding. Use this for structural
   * operations like moveNode that may depend on edges created by any pending save.
   *
   * @param timeoutMs - Timeout in milliseconds (default 5000)
   * @returns Set of node IDs that failed to persist
   */
  async flushAll(timeoutMs = 5000): Promise<Set<string>> {
    // Include nodes that are mid-RPC (executingOperations) or that have a
    // collapsed latest-wins write waiting behind one (queuedOperations), not
    // just nodes with a debounce timer still pending. Otherwise a node whose
    // write is in flight — with a serial-writer follow-up queued behind it —
    // is invisible to this snapshot and flushAll() returns before either
    // write actually lands.
    const allNodeIds = new Set<string>([
      ...this.pendingOperations.keys(),
      ...this.executingOperations.keys(),
      ...this.queuedOperations.keys()
    ]);
    if (allNodeIds.size === 0) {
      return new Set();
    }
    return this.flushAndWaitForNodes(Array.from(allNodeIds), timeoutMs);
  }
}

/**
 * Whether a later write with `nextKey` may replace a waiting write with
 * `waitingKey` — see `PersistOptions.collapseKey`.
 */
function canReplace(waitingKey: string | undefined, nextKey: string | undefined): boolean {
  return waitingKey === undefined || waitingKey === nextKey;
}

// Simple error class for cancelled operations
export class OperationCancelledError extends Error {
  constructor(message = 'Operation cancelled') {
    super(message);
    this.name = 'OperationCancelledError';
  }
}

/**
 * Thrown by `runOperation`'s dependency-wait loop (see `persist()`'s
 * `dependencies` option) when a dependency — another node's persist
 * operation, or an arbitrary lambda dependency — fails or is cancelled
 * before this operation's own `op()` ever runs.
 *
 * Deliberately NOT a subclass of `OperationCancelledError`, even though the
 * most common cause is a dependency being cancelled (whose promise rejects
 * with exactly that type): every `persist()` caller's `.catch(err => ...)`
 * treats `err instanceof OperationCancelledError` as "I was personally
 * cancelled — a newer write for the SAME node supersedes me, ignore this."
 * That's true when `cancelPending()`/`clearQueued()`/the queue-overwrite
 * path rejects THIS operation's own promise directly. It is NOT true here:
 * this operation was never itself cancelled, and nothing else is going to
 * retry its write — a DIFFERENT node it depended on didn't complete, so its
 * own backend RPC never even had a chance to fire. Without a distinct type,
 * a propagated dependency cancellation would be misclassified by every one
 * of those `.catch` sites as "expected, ignore it" and silently swallowed.
 *
 * `cause` preserves the original error (which may itself be an
 * `OperationCancelledError`, an OCC/version-conflict error, or any other
 * write failure) for callers that want to inspect it; `.catch` sites that
 * don't care can just treat any `DependencyFailedError` as a generic
 * failure to surface, the same way they already treat any other non-
 * cancellation error.
 */
export class DependencyFailedError extends Error {
  constructor(
    public readonly dependencyId: string,
    public readonly cause: Error
  ) {
    super(`Dependency "${dependencyId}" failed or was cancelled: ${cause.message}`);
    this.name = 'DependencyFailedError';
  }
}
