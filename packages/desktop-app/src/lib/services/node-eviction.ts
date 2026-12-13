/**
 * Reachability tracking and eviction for the node store (multi-tab memory).
 *
 * The store is a single global cache shared by every open tab and pane, and nothing else
 * removes a node once loaded, so a long session that visits many documents would
 * accumulate all of them. `navigation.svelte.ts` reports the document roots of the open
 * tabs, and components pin nodes they show outside the tree; a cached node that nothing
 * open can reach becomes eligible for eviction after a short inactivity window, not at
 * once, so a quick tab switch or an accidental close-and-reopen does not thrash.
 *
 * Reachability has two channels, either of which is enough:
 *
 * 1. STRUCTURAL: walking the node's `structureTree` ancestor chain reaches an open
 *    document root.
 * 2. PINNED: a component reported the node directly with `pinNodes`. This is the case for
 *    anything that crosses the tree rather than follows it: the matched rows of a query,
 *    Kanban or table view, an inline `[[wikilink]]` or mention, a relation-field value, a
 *    backlink.
 *
 * This module holds no node data and imports neither the data module nor the persistence
 * module: the store tells it which ids are cached, whether a node has a write in flight,
 * and what evicting one means (see `EvictionHost`).
 */

import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';


/** What the eviction module needs from the store. */
export interface EvictionHost {
  /** Every cached node id. */
  cachedIds(): Iterable<string>;
  isCached(nodeId: string): boolean;
  /** Whether the node has an unflushed, in-flight or queued write, or an open batch. */
  hasPendingWrite(nodeId: string): boolean;
  /** Drop the node and every per-node entry the store keeps for it. */
  evict(nodeId: string): void;
  /** The open roots changed; a placeholder no tab shows any more may go. */
  openRootsChanged(openRootIds: ReadonlySet<string>): void;
}

export class NodeEviction {
  /** Root node ids of every currently open tab/pane, as last reported by
   * `navigation.svelte.ts`. See `isReachable` and `hasOpenDocumentReport`. */
  private openDocumentRootIds = new Set<string>();

  /**
   * True once `updateOpenDocumentRoots` has been called at least once.
   * Distinguishes "no report yet" (eviction dormant — see `isReachable`)
   * from "reported, and the open set happens to be empty" (e.g. every tab
   * just closed) — both leave `openDocumentRootIds` empty, but only the
   * latter is real information that nothing is reachable.
   */
  private hasOpenDocumentReport = false;

  /** Owner id (one per pinning component instance) -> the node ids it is
   * currently pinning reachable. See `pinNodes`. */
  private pinnedByOwner = new Map<string, Set<string>>();

  /** node id -> number of owners currently pinning it reachable. A node
   * with a nonzero count here is reachable regardless of its structural
   * position — see `isReachable`. Derived from `pinnedByOwner`, kept as a
   * separate reverse index so a per-node reachability check is O(1) rather
   * than a scan over every owner. */
  private pinnedNodeRefCounts = new Map<string, number>();

  /** nodeId -> scheduled eviction timer and the time it is due, for a node
   * currently unreachable from every open tab/pane and waiting out
   * `evictionInactivityMs`. */
  private evictionTimers = new Map<
    string,
    { timer: ReturnType<typeof setTimeout>; dueAt: number }
  >();

  /**
   * How long a node must stay unreachable from every open tab/pane before
   * it is evicted. Long enough that ordinary quick tab-switching or an
   * accidental close-and-reopen never trips it, short enough to reclaim
   * memory well within a single working session. Overridable in tests via
   * `__setEvictionInactivityMsForTesting` so eviction tests don't wait 30
   * real seconds.
   */
  private evictionInactivityMs = 30_000;

  /** Window within which due eviction candidates are handled together. See
   * `attemptEviction`. */
  private static readonly EVICTION_COALESCE_MS = 1_000;

  /**
   * Replace the set of open-tab/pane document roots and re-evaluate every
   * cached node's reachability against it. Called by `navigation.svelte.ts`
   * with the FULL current list (not a delta) on every tab-state mutation, so
   * a node whose last open tab just closed drops out of reachability here,
   * and a node reopened before its eviction timer fired has that timer
   * cancelled by the same sweep. No-ops when the set is unchanged (the
   * common case — most nav interactions, e.g. resizing a pane or switching
   * the active tab, don't change which documents are open) to avoid sweeping
   * every cached node on every such interaction.
   */
  updateOpenDocumentRoots(rootNodeIds: Iterable<string>): void {
    const next = new Set(rootNodeIds);
    const isFirstReport = !this.hasOpenDocumentReport;
    this.hasOpenDocumentReport = true;

    if (!isFirstReport && NodeEviction.setsEqual(next, this.openDocumentRootIds)) return;
    this.openDocumentRootIds = next;
    this.host.openRootsChanged(next);
    this.reconcileEvictionCandidates();
  }

  /**
   * Declare the full set of node ids `ownerId` is currently displaying,
   * OUTSIDE the structureTree-walk reachability model — e.g. a query/
   * Kanban/table view's matched rows (which live under unrelated parent
   * documents, not as children of the query node) or an inline
   * `[[wikilink]]`/mention reference, relation-field value, or backlink
   * (resolved via `getNode`/`ensureNode`, neither of which touches
   * `structureTree`). A pinned node is reachable regardless of its
   * structural position, for as long as ANY owner pins it.
   *
   * Replaces `ownerId`'s previous pin set wholesale (not a delta) — call
   * again with the updated list on every change, and with an empty list (or
   * `unpinAll`) once nothing is pinned / on unmount. Typical call site:
   *
   *   $effect(() => pinReachableNodes(ownerId, [id]));
   *
   * `$effect`'s automatic cleanup-before-rerun/unmount is what keeps a
   * changing or ending pin set from leaking — see
   * `$lib/utils/pin-node-reachability.ts`.
   */
  pinNodes(ownerId: string, nodeIds: Iterable<string>): void {
    const next = new Set(nodeIds);
    const previous = this.pinnedByOwner.get(ownerId);

    if (previous && NodeEviction.setsEqual(next, previous)) return;

    if (previous) {
      for (const id of previous) {
        if (!next.has(id)) this.decrementPinRefCount(id);
      }
    }
    for (const id of next) {
      if (!previous?.has(id)) this.incrementPinRefCount(id);
    }

    if (next.size === 0) {
      this.pinnedByOwner.delete(ownerId);
    } else {
      this.pinnedByOwner.set(ownerId, next);
    }

    // A newly-pinned node may need its pending eviction cancelled; a
    // newly-unpinned one (last owner released it) may need to be scheduled.
    this.reconcileEvictionCandidates();
  }

  /** Remove every pin `ownerId` holds (component unmount). Equivalent to
   * `pinNodes(ownerId, [])`. */
  unpinAll(ownerId: string): void {
    this.pinNodes(ownerId, []);
  }

  private incrementPinRefCount(nodeId: string): void {
    this.pinnedNodeRefCounts.set(nodeId, (this.pinnedNodeRefCounts.get(nodeId) ?? 0) + 1);
  }

  private decrementPinRefCount(nodeId: string): void {
    const count = this.pinnedNodeRefCounts.get(nodeId) ?? 0;
    if (count <= 1) {
      this.pinnedNodeRefCounts.delete(nodeId);
    } else {
      this.pinnedNodeRefCounts.set(nodeId, count - 1);
    }
  }

  private static setsEqual(a: ReadonlySet<string>, b: ReadonlySet<string>): boolean {
    if (a.size !== b.size) return false;
    for (const id of a) {
      if (!b.has(id)) return false;
    }
    return true;
  }

  /**
   * Sweep every currently-cached node: schedule eviction for one that just
   * became unreachable (unless already scheduled), and cancel any pending
   * eviction for one that just became reachable again.
   */
  private reconcileEvictionCandidates(): void {
    const anchorAncestors = this.collectAnchorAncestors();
    for (const nodeId of this.host.cachedIds()) {
      if (this.isReachable(nodeId, anchorAncestors)) {
        this.cancelPendingEviction(nodeId);
      } else if (!this.evictionTimers.has(nodeId)) {
        this.scheduleEviction(nodeId);
      }
    }
  }

  /**
   * True when `nodeId` is explicitly pinned (see `pinNodes`), or when
   * `nodeId` — or an ancestor reached by walking `structureTree` parent
   * edges — is the root document of a currently open tab/pane, or when
   * `nodeId` is an ancestor of an open root or a pinned node (see
   * `collectAnchorAncestors`).
   *
   * Before the first `updateOpenDocumentRoots` report (i.e. every caller
   * that isn't `navigation.svelte.ts` — most unit tests included), the
   * reachable-roots set is empty and this always returns true: eviction
   * stays fully dormant until navigation actually starts reporting real tab
   * state, rather than evicting nodes no caller ever declared "open".
   */
  private isReachable(nodeId: string, anchorAncestors: ReadonlySet<string>): boolean {
    if (!this.hasOpenDocumentReport) return true;
    if (this.pinnedNodeRefCounts.has(nodeId)) return true;
    if (!structureTree) return true;
    if (anchorAncestors.has(nodeId)) return true;

    let current: string | null = nodeId;
    const visited = new Set<string>();
    while (current !== null) {
      if (this.openDocumentRootIds.has(current)) return true;
      if (visited.has(current)) return false; // defensive cycle guard
      visited.add(current);
      current = structureTree.getParent(current);
    }
    return false;
  }

  /**
   * Every cached ancestor of an open tab/pane root or a pinned node. These
   * stay cached even though no open view displays them: their edges are the
   * only record of where a zoomed-in or pinned node sits in its document,
   * which outdent (moving a top-level item to its root's parent) and
   * navigation-ancestor resolution both read from `structureTree`. Keeping
   * the chain costs one node per level, not the ancestors' other subtrees.
   */
  private collectAnchorAncestors(): Set<string> {
    const ancestors = new Set<string>();
    if (!structureTree) return ancestors;
    const walkUp = (anchorId: string) => {
      let current = structureTree.getParent(anchorId);
      while (current !== null && !ancestors.has(current)) {
        ancestors.add(current);
        current = structureTree.getParent(current);
      }
    };
    for (const rootId of this.openDocumentRootIds) walkUp(rootId);
    for (const pinnedId of this.pinnedNodeRefCounts.keys()) walkUp(pinnedId);
    return ancestors;
  }

  private scheduleEviction(nodeId: string): void {
    const dueAt = performance.now() + this.evictionInactivityMs;
    const timer = setTimeout(() => this.attemptEviction(nodeId), this.evictionInactivityMs);
    this.evictionTimers.set(nodeId, { timer, dueAt });
  }

  private cancelPendingEviction(nodeId: string): void {
    const entry = this.evictionTimers.get(nodeId);
    if (entry !== undefined) {
      clearTimeout(entry.timer);
      this.evictionTimers.delete(nodeId);
    }
  }

  /**
   * Fires after a node has sat unreachable for `evictionInactivityMs`.
   * Re-verifies both eviction constraints before actually dropping it, since
   * either can have changed since the timer was scheduled:
   *
   * - Reachability: `updateOpenDocumentRoots` cancels this timer as soon as
   *   a report makes the node reachable again, but re-checking here is a
   *   cheap final guard against ordering surprises.
   * - Pending write: never evict a node with an unflushed, in-flight, or
   *   queued persistence operation (PersistenceCoordinator.hasPending), or
   *   an uncommitted atomic batch (activeBatches) — losing an unsaved edit
   *   is strictly worse than a delayed eviction. Re-schedule rather than
   *   drop candidacy so a long-running write doesn't permanently pin the
   *   node in memory once it finally settles.
   *
   * Closing a document schedules every one of its nodes in the same sweep,
   * so their timers come due within moments of each other. The first to
   * fire handles every candidate due within `EVICTION_COALESCE_MS` of it, in
   * one `structureTree` batch, so a closed document costs one reactive tree
   * update rather than one per node. Evicting a candidate that little early
   * is harmless: each is still re-checked by `evictIfSettled`.
   */
  private attemptEviction(nodeId: string): void {
    const firing = this.evictionTimers.get(nodeId);
    this.evictionTimers.delete(nodeId);
    const due = [nodeId];
    if (firing) {
      for (const [id, entry] of this.evictionTimers) {
        if (entry.dueAt > firing.dueAt + NodeEviction.EVICTION_COALESCE_MS) continue;
        clearTimeout(entry.timer);
        this.evictionTimers.delete(id);
        due.push(id);
      }
    }

    const anchorAncestors = this.collectAnchorAncestors();
    const evictDue = () => {
      for (const id of due) this.evictIfSettled(id, anchorAncestors);
    };
    if (structureTree) {
      structureTree.runBatch(evictDue);
    } else {
      evictDue();
    }
  }

  private evictIfSettled(nodeId: string, anchorAncestors: ReadonlySet<string>): void {
    if (!this.host.isCached(nodeId)) return; // deleted meanwhile
    if (this.isReachable(nodeId, anchorAncestors)) return; // reopened — nothing to do

    if (this.host.hasPendingWrite(nodeId) || this.hasCachedChildWithPendingWrite(nodeId)) {
      this.scheduleEviction(nodeId);
      return;
    }

    this.host.evict(nodeId);
  }

  /**
   * Evicting a node drops its children's parent edges (see `evictNode`),
   * and a child's pending CREATE resolves its parent from `structureTree`
   * when it fires. So a parent stays cached until every cached child's
   * write has settled; the child's own eviction is deferred the same way.
   */
  private hasCachedChildWithPendingWrite(nodeId: string): boolean {
    if (!structureTree) return false;
    // The `nodes.has` filter is defensive: eviction keeps the tree free of
    // uncached children, but a tree edge can still arrive ahead of its node.
    return structureTree
      .getChildren(nodeId)
      .some((childId) => this.host.isCached(childId) && this.host.hasPendingWrite(childId));
  }

  constructor(private readonly host: EvictionHost) {}

  /** Stop a node's pending eviction: it is gone, so nothing is left to evict. */
  cancel(nodeId: string): void {
    this.cancelPendingEviction(nodeId);
  }

  /** Forget every report, pin and timer. */
  reset(): void {
    for (const { timer } of this.evictionTimers.values()) {
      clearTimeout(timer);
    }
    this.evictionTimers.clear();
    this.openDocumentRootIds.clear();
    this.hasOpenDocumentReport = false;
    this.pinnedByOwner.clear();
    this.pinnedNodeRefCounts.clear();
  }

  /** Test-only: override the inactivity threshold so eviction tests don't need to wait
   * out the real 30-second production default. */
  setInactivityMsForTesting(ms: number): void {
    this.evictionInactivityMs = ms;
  }

  resetInactivityMs(): void {
    this.evictionInactivityMs = 30_000;
  }

  /** Test-only: number of nodes unreachable and waiting out their inactivity window. */
  pendingCountForTesting(): number {
    return this.evictionTimers.size;
  }
}
