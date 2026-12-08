/**
 * How the frontend catches up with change events it missed, and how a read
 * from the daemon avoids undoing an event that arrived while it was in flight.
 *
 * Missed events: the daemon ends a watch stream whose subscriber fell behind,
 * and the app's watcher emits `watch:resubscribed` once a stream reopens on
 * the same database. The daemon also sends no window the events of its own
 * writes, so a write that changes what the window shows without placing it
 * (a merge) is caught up the same way. Either calls `notifyWatchCatchUp`
 * (through `catchUpAfterMissedEvents` in `missed-events-catch-up.ts`), and each open
 * viewer re-reads what it shows.
 *
 * Reads racing events: a tree read is a snapshot taken when the daemon served
 * it, and an event that arrives while the read is in flight may describe a
 * newer state. Edges carry no version, so the listener stamps every id an
 * event touches while a read is in flight, and the read leaves a stamped id as
 * the event set it. Stamps are kept only while a read is in flight.
 */

let sequence = 0;
let readsInFlight = 0;
let readsStarted = 0;
const stamps = new Map<string, number>();

/** A read in flight: its number, in the order reads started, and the sequence then. */
export interface ReadTicket {
  readonly number: number;
  readonly startedAt: number;
}

/** What an event changed: a node's data, or the edge that places a child. */
export type ChangeKind = 'node' | 'edge';

/** Record that an event changed `id`'s node data or the edge placing it. */
export function stampChange(kind: ChangeKind, id: string): void {
  if (readsInFlight === 0) return;
  sequence++;
  stamps.set(`${kind}:${id}`, sequence);
}

/** Start a read; call `endRead` once it is applied or has failed. */
export function beginRead(): ReadTicket {
  readsInFlight++;
  return { number: ++readsStarted, startedAt: sequence };
}

export function endRead(): void {
  readsInFlight = Math.max(0, readsInFlight - 1);
  if (readsInFlight === 0) stamps.clear();
}

/** Whether an event changed `id`'s node data or edge after the read began. */
export function changedSince(ticket: ReadTicket, kind: ChangeKind, id: string): boolean {
  return (stamps.get(`${kind}:${id}`) ?? 0) > ticket.startedAt;
}

type CatchUpListener = () => void;
const catchUpListeners = new Set<CatchUpListener>();

/** Run `listener` whenever this window may have missed events: a reopened watch stream, or a write of its own whose events it never gets. */
export function onWatchCatchUp(listener: CatchUpListener): () => void {
  catchUpListeners.add(listener);
  return () => catchUpListeners.delete(listener);
}

export function notifyWatchCatchUp(): void {
  for (const listener of [...catchUpListeners]) listener();
}

/** Test-only: forget every stamp, read and listener. */
export function resetEventCatchUp(): void {
  sequence = 0;
  readsInFlight = 0;
  readsStarted = 0;
  stamps.clear();
  catchUpListeners.clear();
}
