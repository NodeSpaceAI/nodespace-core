/**
 * Pending Operations Tracker
 *
 * Tracks pending move operations to prevent race conditions between
 * indent/outdent and content updates. This is in a separate module
 * to avoid circular dependencies between SharedNodeStore and ReactiveNodeService.
 */

import { createLogger } from '$lib/utils/logger';
import { stampChange } from './event-catch-up';

const log = createLogger('PendingOps');

/**
 * Handed to a move's body by `trackMoveOperation()`. A move flushes the moved
 * node's pending writes before sending, so it calls `coverWritesThrough()`
 * with the persistence sequence (`SharedNodeStore.persistenceSequence()`)
 * immediately before that flush: every write registered up to then is one the
 * move waits on, and must therefore not wait on the move.
 */
export interface MoveTicket {
  coverWritesThrough(sequence: number): void;
}

interface TrackedMove {
  promise: Promise<void>;
  /** Last persistence sequence this move's flush waits on; null until it flushes. */
  coversWritesThrough: number | null;
}

// Track pending move operations to prevent race conditions
// When indent/outdent fires a moveNodeCommand, subsequent operations must wait for it
const pendingMoves = new Map<string, Set<TrackedMove>>();

/**
 * Wait for all pending move operations to complete before starting a new hierarchy change.
 * This prevents "Sibling not found" errors during rapid Enter+Tab+Shift+Tab sequences.
 *
 * Race condition scenario:
 * 1. User indents B under A (fires moveNodeCommand async)
 * 2. User immediately outdents C (which inserts After B via InsertPosition)
 * 3. If step 1's moveNodeCommand hasn't completed, edge A→B doesn't exist yet
 * 4. Backend fails with "Sibling not found: B" because B isn't in A's has_child edges
 */
export async function waitForPendingMoveOperations(): Promise<void> {
  if (pendingMoves.size === 0) return;
  const promises = [...pendingMoves.values()].flatMap((moves) =>
    [...moves].map((move) => move.promise)
  );
  await Promise.all(promises);
}

/**
 * Run a move operation and track it until it settles, under every node it
 * moves: `nodeIds` names the moved nodes themselves (a merge that promotes
 * children names the children, not only the merged parent), so a write to any
 * of them is ordered behind the move.
 *
 * `run` starts synchronously, before the move is registered, so a
 * `waitForPendingMoveOperations()` at its start waits only on earlier moves.
 */
export function trackMoveOperation(
  nodeIds: string | readonly string[],
  run: (ticket: MoveTicket) => Promise<void>
): Promise<void> {
  const keys = typeof nodeIds === 'string' ? [nodeIds] : [...new Set(nodeIds)];
  const label = keys.map((id) => id.substring(0, 8)).join(',');
  log.debug(`Tracking move for ${label}`);
  const move: TrackedMove = { promise: Promise.resolve(), coversWritesThrough: null };
  const operation = run({
    coverWritesThrough: (sequence) => {
      move.coversWritesThrough = sequence;
    }
  });
  move.promise = operation.finally(() => {
    log.debug(`Move completed for ${label}`);
    for (const key of keys) {
      // The daemon sends this window no event for its own move; a tree read
      // in flight leaves the moved node where the move put it.
      stampChange('edge', key);
      const moves = pendingMoves.get(key);
      moves?.delete(move);
      if (moves?.size === 0) pendingMoves.delete(key);
    }
  });
  for (const key of keys) {
    const moves = pendingMoves.get(key) ?? new Set<TrackedMove>();
    moves.add(move);
    pendingMoves.set(key, moves);
  }
  return move.promise;
}

/** Edge writes in flight that are not tracked moves, counted per node id. */
const pendingEdgeWrites = new Map<string, number>();

/**
 * Mark `nodeIds` as having an edge written for them until `write` settles,
 * then stamp them, so a tree read in flight leaves their edges as this window
 * set them (the daemon sends a window no events for its own writes). Used for
 * a child transfer, whose optimistic move happens before its write starts. It
 * does not order other moves or writes behind it, as `trackMoveOperation` does.
 */
export function trackEdgeWrite(nodeIds: readonly string[], write: Promise<unknown>): void {
  if (nodeIds.length === 0) return;
  for (const id of nodeIds) pendingEdgeWrites.set(id, (pendingEdgeWrites.get(id) ?? 0) + 1);
  const settle = () => {
    for (const id of nodeIds) {
      stampChange('edge', id);
      const count = (pendingEdgeWrites.get(id) ?? 1) - 1;
      if (count === 0) pendingEdgeWrites.delete(id);
      else pendingEdgeWrites.set(id, count);
    }
  };
  write.then(settle, settle);
}

/** Whether a move or another edge write of `nodeId` is still in flight. */
export function hasPendingEdgeWrite(nodeId: string): boolean {
  return (pendingMoves.get(nodeId)?.size ?? 0) > 0 || pendingEdgeWrites.has(nodeId);
}

/**
 * The pending moves of `nodeId` that the write with persistence sequence
 * `writeSequence` must wait for, or undefined when there are none.
 *
 * A move bumps the node's version server-side, so a write sent before it lands
 * would conflict on a stale version. But a move also waits for the node's
 * pending writes before it sends, and a write that waited on such a move would
 * never finish. So a write waits only for moves whose flush does not cover it:
 * moves that have flushed, and flushed before the write was registered. A move
 * that has not flushed yet will wait for the write instead.
 */
export function movesAheadOfWrite(
  nodeId: string,
  writeSequence: number
): Promise<void> | undefined {
  const moves = pendingMoves.get(nodeId);
  if (!moves) return undefined;
  const ahead = [...moves].filter(
    (move) => move.coversWritesThrough !== null && move.coversWritesThrough < writeSequence
  );
  log.debug(
    `movesAheadOfWrite(${nodeId.substring(0, 8)}, #${writeSequence}): ${ahead.length} of ${moves.size}`
  );
  if (ahead.length === 0) return undefined;
  return Promise.all(ahead.map((move) => move.promise.catch(() => {}))).then(() => {});
}
