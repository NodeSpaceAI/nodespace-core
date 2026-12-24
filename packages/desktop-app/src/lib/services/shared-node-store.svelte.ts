/**
 * SharedNodeStore - Singleton Reactive Store for Multi-Viewer Support
 *
 * - Single source of truth for all node data (Svelte 5 $state)
 * - Observer pattern for viewer subscriptions
 * - Real-time synchronization across multiple viewers
 * - Optimistic updates with rollback
 * - Performance tracking and metrics
 *
 * Architecture:
 * - Singleton pattern ensures single shared store
 * - Multiple ReactiveNodeService instances read from same store
 * - Per-viewer UI state (expand/collapse, focus) stored separately
 * - Database writes serialized per-node by SimplePersistenceCoordinator
 */

import { SvelteMap } from 'svelte/reactivity';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { requiresAtomicBatching } from '$lib/utils/atomic-batching';
import { shouldLogDatabaseErrors, isTestEnvironment } from '$lib/utils/test-environment';
import { backendAdapter } from './backend-adapter';
import { applyChildPlacement } from './hierarchy-sync';
import { isVersionConflict, isSubtreeAccessDenied, isPlayRuleRejected } from '$lib/types/errors';
import { showSubtreeAccessDenied } from './subtree-access-denied.svelte';
import { isValidDateId } from '$lib/types/date-node';
import { createLogger } from '$lib/utils/logger';
import { hasPendingEdgeWrite, movesAheadOfWrite } from './pending-operations';
import { beginRead, changedSince, endRead, stampChange } from './event-catch-up';
import { onDaemonReconnect } from './daemon-status';
import { NodeEviction } from './node-eviction';
import {
  SimplePersistenceCoordinator as PersistenceCoordinator,
  OperationCancelledError
} from './persistence-coordinator';
import { NodeState, type Patch } from './node-state';
import { TypedWriteQueue, type PendingTypedWrite, type TypedNodeType } from './typed-write-queue';

export type { TypedNodeType };
import { reportRemoteNodeApplied } from './remote-node-events';
import type { Node } from '$lib/types';
import type { NodeReference } from '$lib/types/node';
import type {
  CollectionNodeUpdate,
  DatabaseSettingsNodeUpdate,
  DecisionNodeUpdate,
  IssueNodeUpdate,
  PersonNodeUpdate,
  PlayNodeUpdate,
  ProjectNodeUpdate,
  QueryNodeUpdate,
  SkillNodeUpdate,
  SoftwareProjectNodeUpdate,
  SpecNodeUpdate,
  TaskNodeUpdate
} from '$lib/types';
import {
  TYPED_CORE_FIELDS,
  hasTypedUpdate,
  typedCoreKeys,
  writableTypedCoreKeys
} from '$lib/types/typed-core-fields';
import type { InsertPosition } from '$lib/services/backend-adapter';
import type {
  NodeUpdate,
  UpdateSource,
  NodeChangeCallback,
  Unsubscribe,
  StoreMetrics,
  UpdateOptions
} from '$lib/types/update-protocol';
import {
  conflictNotifications,
  type ConflictNotification
} from '$lib/stores/conflict-notifications.svelte';
import { normalizeNodeData, mergeProperties, promoteTypedFields } from './node-normalize';
import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
import { isA, isExactly } from '$lib/types/core-node-types';

const CONFLICT_MESSAGE: Record<ConflictNotification['conflictType'], string> = {
  'version-mismatch': 'Your edit conflicted with a remote change',
  'deleted-node': 'The node you edited was deleted by another pane',
  'child-transfer-failure': "Changes couldn't be saved. Please try again.",
  'write-failure': "Your change couldn't be saved. Please check your connection.",
  // Surfaced by the app-shell startup check (ADR-068 conflict journal) with
  // its own count-aware message; this entry only keeps the map exhaustive
  // over the union.
  'conflict-journal': 'An unresolved conflict is waiting for review',
  // Fallback only — the real call site (isPlayRuleRejected branch) always
  // passes the rejecting rule's own author-supplied message instead of this
  // generic text; this entry only keeps the map exhaustive over the union.
  'play-rule-rejected': "Your change wasn't allowed"
};

const log = createLogger('SharedNodeStore');

/**
 * Source reported for each node `clearAll()` evicts. The node passed alongside
 * it is the last cached value of a node that is no longer in the store — not a
 * newly created or updated node — so subscribers that fold incoming nodes into
 * a view must skip it (see `isStoreEviction`).
 */
export const STORE_CLEARED_SOURCE = Object.freeze({
  type: 'database',
  reason: 'store-cleared'
} as const);

/** Whether a subscription notification reports a node evicted by `clearAll()`. */
export function isStoreEviction(source: UpdateSource): boolean {
  return source.type === 'database' && source.reason === STORE_CLEARED_SOURCE.reason;
}

// ============================================================================
// Database Write Coordination (Phase 2.4)
// ============================================================================
// NOTE: Database write coordination is now handled by PersistenceCoordinator
// All persistence operations delegate to PersistenceCoordinator.getInstance().persist()

// ============================================================================
// Constants
// ============================================================================

/**
 * Default timeout for batch updates (milliseconds)
 * Batches auto-commit after this duration of inactivity
 * Timer resets on each change, so batch only commits after true inactivity
 */
const DEFAULT_BATCH_TIMEOUT_MS = 2000; // 2 seconds

/**
 * Subscription metadata for debugging and cleanup
 */
interface Subscription {
  id: string;
  nodeId: string | null; // null = subscribe to all nodes
  callback: NodeChangeCallback;
  createdAt: number;
  callCount: number;
}


/** The typed skill fields a skill is found by, besides its name (`content`). */
const SKILL_TEXT_FIELDS = ['useFor', 'notFor'];

/**
 * Whether a typed skill write changes what the skill is found by, so its save
 * asks for the closest skills.
 */
function changesSkillText(fields: Record<string, unknown>): boolean {
  return SKILL_TEXT_FIELDS.some((field) => field in fields);
}

/** Send a typed update through the backend update for its type. */
function sendTypedUpdate(
  nodeType: TypedNodeType,
  nodeId: string,
  version: number,
  payload: Record<string, unknown>
): Promise<unknown> {
  return TYPED_UPDATERS[nodeType](nodeId, version, payload);
}

const TYPED_UPDATERS: Record<
  TypedNodeType,
  (nodeId: string, version: number, payload: Record<string, unknown>) => Promise<unknown>
> = {
  task: (nodeId, version, payload) =>
    backendAdapter.updateTaskNode(nodeId, version, payload as TaskNodeUpdate),
  issue: (nodeId, version, payload) =>
    backendAdapter.updateIssueNode(nodeId, version, payload as IssueNodeUpdate),
  person: (nodeId, version, payload) =>
    backendAdapter.updatePersonNode(nodeId, version, payload as PersonNodeUpdate),
  project: (nodeId, version, payload) =>
    backendAdapter.updateProjectNode(nodeId, version, payload as ProjectNodeUpdate),
  'software-project': (nodeId, version, payload) =>
    backendAdapter.updateSoftwareProjectNode(nodeId, version, payload as SoftwareProjectNodeUpdate),
  collection: (nodeId, version, payload) =>
    backendAdapter.updateCollectionNode(nodeId, version, payload as CollectionNodeUpdate),
  spec: (nodeId, version, payload) =>
    backendAdapter.updateSpecNode(nodeId, version, payload as SpecNodeUpdate),
  decision: (nodeId, version, payload) =>
    backendAdapter.updateDecisionNode(nodeId, version, payload as DecisionNodeUpdate),
  skill: async (nodeId, version, payload) => {
    const saved = await backendAdapter.updateSkillNode(
      nodeId,
      version,
      payload as SkillNodeUpdate,
      changesSkillText(payload)
    );
    skillComparisons.record(nodeId, saved.node.content, saved.skillComparison);
    return saved.node;
  },
  'database-settings': (nodeId, version, payload) =>
    backendAdapter.updateDatabaseSettingsNode(
      nodeId,
      version,
      payload as DatabaseSettingsNodeUpdate
    ),
  query: (nodeId, version, payload) =>
    backendAdapter.updateQueryNode(nodeId, version, payload as QueryNodeUpdate),
  play: (nodeId, version, payload) =>
    backendAdapter.updatePlayNode(nodeId, version, payload as PlayNodeUpdate)
};

/**
 * Batch structure for atomic multi-property updates
 * Used for pattern conversions where content + nodeType must persist together
 */
interface ActiveBatch {
  nodeId: string;
  changes: Partial<Node>;
  /** The pending patches the batch's changes were applied as; the commit's write carries them. */
  patches: Patch[];
  batchId: string;
  createdAt: number;
  timeout: ReturnType<typeof setTimeout>;
  timeoutMs: number;
}

/**
 * SharedNodeStore - Reactive singleton store for node data
 *
 * Uses Svelte 5 $state for the nodes Map to provide automatic reactivity.
 * Components using $derived(sharedNodeStore.getNode(nodeId)) will re-render
 * when nodes are added, updated, or removed.
 */
export class SharedNodeStore {
  private static instance: SharedNodeStore | null = null;

  // Core node storage. SvelteMap tracks reads/writes at per-key granularity, so a mutation to
  // one node only invalidates $derived/$effect consumers that read that specific node.
  // Private: every write goes through refresh/forget/forgetAll, which keep
  // `nodeTypes` holding the same keys (hasNode and getNodeType read it).
  private readonly nodes = new SvelteMap<string, Node>();

  // The model behind `nodes`: each node as the daemon last confirmed it, and this client's
  // unacknowledged patches (see `node-state.ts`). `nodes` holds the overlay of the two, so a
  // reader sees confirmed state with pending edits applied, and `refresh` is the only writer.
  private readonly state = new NodeState();

  // Each stored node's type, kept beside `nodes` by refresh/forget/forgetAll. A type is
  // a string, so re-setting an unchanged one signals nothing: a reader of a node's type or
  // existence (hasNode) is not re-run when that node's content changes, as a reader of the
  // node itself is. A parent row lists its child rows through this (row-node-read.ts).
  private nodeTypes = new SvelteMap<string, string>();

  // Track which nodes have been persisted to database
  // Avoids querying database on every update to check existence
  private persistedNodeIds = new Set<string>();

  /** Called after a node's delete has reached the daemon (see `onNodeDeletePersisted`). */
  private readonly deletePersistedListeners = new Set<(nodeId: string) => void>();

  /**
   * Run `listener` each time a node's delete, or a merge's delete, has reached the
   * daemon. This window's own writes are not echoed back as events, so state kept
   * outside this store that the daemon changes along with a delete (what the daemon
   * deletes or moves with the node) is told here. Returns the unsubscribe.
   */
  onNodeDeletePersisted(listener: (nodeId: string) => void): () => void {
    this.deletePersistedListeners.add(listener);
    return () => this.deletePersistedListeners.delete(listener);
  }

  /** Called after a change to a node's content has reached the daemon. */
  private readonly contentPersistedListeners = new Set<(nodeId: string) => void>();

  /**
   * Run `listener` each time a change to a node's content has reached the daemon. State
   * the daemon works out from the content (where a range comment's highlight falls) is
   * read again here, since this window's own writes are not echoed back as events.
   * Returns the unsubscribe.
   */
  onNodeContentPersisted(listener: (nodeId: string) => void): () => void {
    this.contentPersistedListeners.add(listener);
    return () => this.contentPersistedListeners.delete(listener);
  }

  private notifyContentPersisted(nodeId: string): void {
    // A listener's own failure is logged and never marks the write as failed.
    for (const listener of this.contentPersistedListeners) {
      try {
        listener(nodeId);
      } catch (listenerError) {
        log.error(`A content listener failed for ${nodeId}:`, listenerError);
      }
    }
  }

  // NOTE: childrenCache and parentsCache REMOVED
  // Hierarchy is now managed by ReactiveStructureTree (domain events)
  // Use structureTree.getChildren() and structureTree.getParent() instead

  // Subscriptions for change notifications
  private subscriptions = new Map<string, Set<Subscription>>();
  private wildcardSubscriptions = new Set<Subscription>();
  private subscriptionIdCounter = 0;

  // Batch ID counter for unique batch identification
  private batchIdCounter = 0;

  // Performance metrics
  private metrics: StoreMetrics = {
    updateCount: 0,
    avgUpdateTime: 0,
    maxUpdateTime: 0,
    subscriptionCount: 0,
    rollbackCount: 0
  };

  // Typed-field patches written optimistically and not yet sent, per node; see
  // `typed-write-queue.ts`. Whichever write for the node runs next sends them first (see
  // `sendPendingTypedFields()`).
  private unsentTypedWrites = new TypedWriteQueue();

  // Source of collapse keys no other write shares — see `updateNode()`.
  private uniqueWriteKeyCounter = 0;

  // ------------------------------------------------------------------------
  // Reconnect staleness tracking
  //
  // The desktop app's WatchNodes bridge (`watcher.rs`) reconnects with backoff
  // on any daemon disruption (crash, restart, transient h2 error) but opens a
  // fresh live-forward stream with no catch-up replay — any node:created /
  // node:updated / node:deleted events that would have landed during the
  // outage are gone, not merely delayed. A node already cached before the
  // outage is never told it might be missing an update, so it renders
  // whatever it last held (in the worst case, a fresh AI chat conversation
  // cached before its messages were appended) until some unrelated write
  // happens to touch it again.
  //
  // `reconnectGeneration` is bumped once per `onDaemonReconnect` firing (i.e.
  // once per observed outage window). `nodeGeneration` records, per node, the
  // generation it was last written under. A node whose recorded generation is
  // behind the current one may have missed updates and is treated as
  // possibly-stale until the next write refreshes it — see `isPossiblyStale`.
  // ------------------------------------------------------------------------
  private reconnectGeneration = 0;
  private nodeGeneration = new Map<string, number>();

  // Reachability tracking and eviction live in `node-eviction.ts`. The store tells it which
  // ids are cached, whether a node has a write pending, and what evicting one drops.
  private readonly eviction = new NodeEviction({
    cachedIds: () => this.nodes.keys(),
    isCached: (nodeId) => this.nodes.has(nodeId),
    hasPendingWrite: (nodeId) =>
      PersistenceCoordinator.getInstance().hasPending(nodeId) || this.activeBatches.has(nodeId),
    evict: (nodeId) => this.evictNode(nodeId),
    openRootsChanged: (openRootIds) => this.discardClosedPlaceholders(openRootIds)
  });

  /** Replace the set of open-tab/pane document roots; see `NodeEviction`. */
  updateOpenDocumentRoots(rootNodeIds: Iterable<string>): void {
    this.eviction.updateOpenDocumentRoots(rootNodeIds);
  }

  /** Declare the node ids `ownerId` displays outside the tree; see `NodeEviction`. */
  pinNodes(ownerId: string, nodeIds: Iterable<string>): void {
    this.eviction.pinNodes(ownerId, nodeIds);
  }

  /** Remove every pin `ownerId` holds (component unmount). */
  unpinAll(ownerId: string): void {
    this.eviction.unpinAll(ownerId);
  }

  /**
   * An unsaved placeholder lives only for as long as a tab shows it: once one
   * has been open and no tab shows it any more, it is dropped silently.
   */
  private discardClosedPlaceholders(openRootIds: ReadonlySet<string>): void {
    const closed: string[] = [];
    for (const [id, held] of this.unsavedPlaceholders) {
      if (openRootIds.has(id)) held.seenOpen = true;
      else if (held.seenOpen) closed.push(id);
    }
    for (const id of closed) this.discardUnsavedPlaceholder(id);
  }

  /**
   * Drop every per-node bookkeeping entry for an unreachable, fully-settled
   * node — from `nodes` itself plus every other per-node map this file
   * maintains (mirrors the set `deleteNode()`/`clearAll()` already clean
   * up). Purely a local cache decision: the node still exists in the
   * database, just no longer cached in memory — the next `ensureNode` for
   * it fetches fresh.
   *
   * Its `structureTree` edges go too (its entry under its parent and its
   * own child list): the tree must only reference cached nodes, or every
   * later invariant check sees orphan edges. Children still cached (pending
   * their own eviction, or reachable through another tab or a pin) become
   * parentless until this node's children are next loaded.
   */
  private evictNode(nodeId: string): void {
    structureTree?.removeNode(nodeId);
    this.forget(nodeId);
    this.persistedNodeIds.delete(nodeId);
    this.unsavedPlaceholders.delete(nodeId);
    this.unsentTypedWrites.delete(nodeId);
    this.resyncingNodes.delete(nodeId);
    this.resyncQueued.delete(nodeId);
    this.inFlightEnsures.delete(nodeId);
    log.debug(`Evicted unreachable node from cache: ${nodeId}`);
  }

  /**
   * Whether `doLoadChildrenTree` runs `structureTree.assertInvariants` after
   * hydrating. Off under test by default: the `structureTree` singleton
   * accumulates state across tests. See `__setHierarchyInvariantChecksForTesting`.
   */
  private hierarchyInvariantChecksEnabled = !isTestEnvironment();

  /** Test-only: run the post-load hierarchy invariant check under test, for
   * a test that controls `structureTree` state itself. */
  __setHierarchyInvariantChecksForTesting(enabled: boolean): void {
    this.hierarchyInvariantChecksEnabled = enabled;
  }

  /** Test-only: override the inactivity threshold so eviction tests don't
   * need to wait out the real 30-second production default. */
  __setEvictionInactivityMsForTesting(ms: number): void {
    this.eviction.setInactivityMsForTesting(ms);
  }

  /** Test-only: number of nodes currently unreachable and waiting out their
   * inactivity window before eviction. */
  __getPendingEvictionCountForTesting(): number {
    return this.eviction.pendingCountForTesting();
  }

  /**
   * Decide whether the persistence path should clear a CREATE's
   * `InsertPosition.After` hint as "stale" before talking to the backend.
   *
   * `structureTree` is the authoritative source for parent-child relationships.
   * Parent is derived from `structureTree.getParent(nodeId)` at CREATE time.
   *
   * Returns `true` only when `structureTree` reports a parent for the
   * sibling AND that parent disagrees with the new node's
   * `currentParentId`. If `structureTree` has no opinion (`null`), the
   * hint is preserved and the backend's own retry loop handles it —
   * silently clearing a valid hint here is what produced
   * the drop-to-the-top behavior.
   *
   * If `structureTree.getParent` returns `null` we emit a debug log so
   * the frequency of "tree not yet populated at persistence time" is
   * observable; a high rate suggests the persistence call is racing the
   * structureTree population (different code path bug, not this one).
   */
  shouldClearStaleInsertAfter(
    siblingId: string,
    currentParentId: string | null | undefined
  ): boolean {
    const siblingActualParent = structureTree.getParent(siblingId);
    if (siblingActualParent === null) {
      log.debug(
        `shouldClearStaleInsertAfter: structureTree has no parent for sibling ${siblingId.substring(0, 8)} — preserving hint, backend will validate`
      );
      return false;
    }
    return siblingActualParent !== (currentParentId ?? null);
  }

  /**
   * Returns the version the next UpdateNode RPC would send for this node.
   *
   * This is the confirmed version: the daemon's own, never one a local edit made.
   */
  computeOccVersionForUpdate(nodeId: string): number {
    return this.nodes.get(nodeId)?.version ?? 1;
  }

  // Test error tracking (populated only in NODE_ENV='test', cleared between tests)
  private testErrors: Error[] = [];

  // Batch notification flag - when true, subscriber notifications are deferred
  private isBatchingNotifications = false;
  private batchedNotifications = new Map<string, { node: Node; source: UpdateSource }>();

  // Batch update tracking for atomic multi-property updates
  // Used for pattern conversions where content + nodeType must persist together
  private activeBatches = new Map<string, ActiveBatch>();

  // Track pending tree loads to prevent duplicate concurrent loads from multiple tabs
  private pendingTreeLoads = new Map<string, Promise<Node[]>>();
  /** Per parent, the number of the latest tree read applied for it (see `beginRead`). */
  private appliedTreeReads = new Map<string, number>();

  // Track nodes currently being resynced to prevent concurrent resync operations
  private resyncingNodes = new Set<string>();

  // Nodes with a follow-up resync requested while one was already in flight
  // for them — see resyncNodeFromServer()'s idempotency guard.
  private resyncQueued = new Set<string>();

  /**
   * Monotonic database generation. ADR-053 ("One Daemon, Multiple Local
   * Databases") lets the desktop hot-swap the active database; `clearAll()`
   * (invoked by the switch) bumps this counter so any read dispatched against
   * the previous database — whose promise resolves *after* the swap — is
   * detectable as stale and dropped, instead of populating the now-active store
   * with the previous database's rows (orphans unreferenced by the new tree
   * that would otherwise surface via global search / mention resolution until
   * the next reload). Fetch-then-write paths capture `currentEpoch()` before
   * awaiting the daemon and re-check it before applying the result.
   */
  private databaseEpoch = 0;

  private constructor() {
    // Private constructor for singleton
  }

  /**
   * Get singleton instance
   */
  static getInstance(): SharedNodeStore {
    if (!SharedNodeStore.instance) {
      SharedNodeStore.instance = new SharedNodeStore();
    }
    return SharedNodeStore.instance;
  }

  /**
   * Reset singleton (for testing only)
   */
  static resetInstance(): void {
    SharedNodeStore.instance = null;
    PersistenceCoordinator.resetInstance();
  }

  // ========================================================================
  // Persistence Control (Phase 1 of UpdateSource Refactor)
  // ========================================================================

  /**
   * Determine persistence behavior from explicit options and the source type.
   *
   * Priority (highest to lowest):
   * 1. options.markAsPersistedOnly - Mark as persisted without re-persisting
   * 2. options.skipPersistence - Suppress the write; a database source is
   *    still marked persisted, since the row exists in the backend
   * 3. options.persist - Explicit persistence control
   * 4. source.type === 'database' - No write, mark persisted
   * 5. Default: Auto-determine based on source type and changes
   *
   * @returns Object with shouldPersist and shouldMarkAsPersisted flags
   */
  private determinePersistenceBehavior(
    source: UpdateSource,
    options: UpdateOptions,
    _changes?: Partial<Node>
  ): { shouldPersist: boolean; shouldMarkAsPersisted: boolean } {
    // Priority 1: Explicit mark-as-persisted-only (no actual persistence)
    if (options.markAsPersistedOnly) {
      return { shouldPersist: false, shouldMarkAsPersisted: true };
    }

    // Priority 2: Skip persistence flag. It suppresses the write only — a
    // database-sourced node still exists in the backend, so it must still be
    // tracked as persisted. Otherwise a later update to it takes the create
    // path and the backend rejects the duplicate insert.
    if (options.skipPersistence) {
      return { shouldPersist: false, shouldMarkAsPersisted: source.type === 'database' };
    }

    // Priority 3: Explicit persist option (new API)
    if (options.persist !== undefined) {
      if (options.persist === false) {
        // Explicitly skip persistence
        return { shouldPersist: false, shouldMarkAsPersisted: false };
      }
      // persist === true, 'debounced', or 'immediate' - all trigger persistence
      // (Mode selection handled by PersistenceCoordinator)
      return { shouldPersist: true, shouldMarkAsPersisted: false };
    }

    // Priority 4: Legacy source.type === 'database' behavior
    // Database sources mean "loaded from backend, already persisted"
    if (source.type === 'database') {
      return { shouldPersist: false, shouldMarkAsPersisted: true };
    }

    // Priority 5: Default auto-determination
    // External sources and MCP sources trigger persistence
    // Viewer sources depend on context (handled by caller)
    return { shouldPersist: true, shouldMarkAsPersisted: false };
  }

  // ========================================================================
  // Core Node Operations
  // ========================================================================

  /**
   * Write the overlay of `nodeId` (confirmed with its pending patches applied) into the
   * reactive map, or remove the entry when the model holds nothing for it. The only writer
   * of `nodes`/`nodeTypes`.
   *
   * `SvelteMap.set()` only signals a key's consumers when the new value is a different
   * reference (see svelte/src/reactivity/map.js), so the overlay is always stored as a
   * fresh object: a re-set that reuses the held reference would leave every `$derived`
   * and `$effect` that already read it showing the value from before.
   */
  private refresh(nodeId: string): void {
    const overlay = this.state.overlay(nodeId);
    if (!overlay) {
      this.nodes.delete(nodeId);
      this.nodeTypes.delete(nodeId);
      this.nodeGeneration.delete(nodeId);
      return;
    }
    this.nodes.set(nodeId, { ...overlay });
    this.nodeTypes.set(nodeId, overlay.nodeType);
    // Any write — daemon event, optimistic local edit, or a staleness refetch
    // resolving — is fresh-as-of-now evidence for this node, so it no longer needs
    // re-confirming against the current reconnect generation.
    this.nodeGeneration.set(nodeId, this.reconnectGeneration);
  }

  /** Forget a node: its confirmed value, its patches and its cached overlay. */
  private forget(nodeId: string): void {
    this.state.remove(nodeId);
    this.refresh(nodeId);
  }

  private forgetAll(): void {
    this.state.clear();
    this.nodes.clear();
    this.nodeTypes.clear();
    this.nodeGeneration.clear();
  }

  /**
   * Take a node the daemon reported (a write's reply, a fetch, a tree load, a conflict
   * payload, a daemon event) into confirmed state under the version rule of
   * `NodeState.applyConfirmed`. Always applies unless the incoming version is lower than
   * the confirmed one; whether the node is being edited plays no part. A field a pending
   * patch also sets, which the daemon changed to a different value, raises one
   * version-mismatch conflict notification per node.
   *
   * @param flagConflicts - false where the caller raises its own conflict notification
   * @returns whether the node became the confirmed value
   */
  private applyDaemonNode(node: Node, flagConflicts = true): boolean {
    const result = this.state.applyConfirmed(node);
    if (!result.applied) return false;
    if (flagConflicts && result.newer && result.conflictingFields.length > 0) {
      log.debug(`Remote update conflicts with pending edits on ${node.id}`, {
        fields: result.conflictingFields
      });
      this.flagVersionConflict(node.id);
    }
    this.refresh(node.id);
    return true;
  }

  /** Raise the version-mismatch notification for a node, once while one is showing. */
  private flagVersionConflict(nodeId: string): void {
    const alreadyFlagged = conflictNotifications.notifications.some(
      (n) => n.nodeId === nodeId && n.conflictType === 'version-mismatch'
    );
    if (!alreadyFlagged) {
      conflictNotifications.add({
        nodeId,
        message: CONFLICT_MESSAGE['version-mismatch'],
        conflictType: 'version-mismatch'
      });
    }
  }

  /**
   * A write reached the daemon. Its reply (when it carries the node) becomes confirmed
   * state, and the patches the write covered are dropped; a newer patch stays and
   * keeps showing over the reply. Subscribers hear about it only when the daemon
   * changed the title.
   */
  private acknowledge(
    nodeId: string,
    reply: Node | null | undefined,
    covered: Patch[],
    supersedesLocalOnly = true
  ): void {
    const before = this.nodes.get(nodeId);
    if (reply && reply.id === nodeId) {
      this.state.applyConfirmed(reply, supersedesLocalOnly);
    } else {
      // The write was accepted and the daemon sent no node back: what was sent is what
      // it now holds, so the covered patches become confirmed state.
      const sent = this.state.overlay(nodeId, covered);
      if (sent) this.state.applyConfirmed(sent, false);
    }
    for (const patch of covered) this.state.dropPatch(nodeId, patch);
    this.refresh(nodeId);
    const after = this.nodes.get(nodeId);
    if (after && before && after.title !== before.title) {
      this.notifySubscribers(nodeId, after, { type: 'database', reason: 'write-acknowledged' });
    }
  }

  /**
   * The patches a create sends: every patch held when it reads the node, except the typed
   * fields staged for their own typed update (a create does not carry those).
   */
  private createCoveredPatches(nodeId: string): Patch[] {
    const staged = new Set(this.unsentTypedWrites.get(nodeId)?.patches ?? []);
    return this.state.getPatches(nodeId).filter((patch) => !staged.has(patch));
  }

  /** A write failed or never ran: its patches go and readers see what remains. */
  private dropPatches(nodeId: string, patches: Patch[]): void {
    for (const patch of patches) this.state.dropPatch(nodeId, patch);
    this.refresh(nodeId);
  }

  /**
   * Get a node by ID
   */
  getNode(nodeId: string): Node | undefined {
    return this.nodes.get(nodeId);
  }

  /**
   * A stored node's type, or undefined when the store does not hold the node. In a
   * reactive context this depends on the type only: an edit that keeps the type does
   * not re-run the reader.
   */
  getNodeType(nodeId: string): string | undefined {
    return this.nodeTypes.get(nodeId);
  }

  /**
   * All nodes: the store's reactive map, read-only to callers (writes go through the store)
   */
  getAllNodes(): ReadonlyMap<string, Node> {
    return this.nodes;
  }

  /**
   * Get child nodes for a parent (synchronous, in-memory lookup)
   *
   * This is a convenience method that combines:
   * 1. structureTree.getChildren(parentId) - get ordered child IDs
   * 2. Map lookup for each ID - get Node objects
   *
   * Use this when you need Node objects, not just IDs.
   * For IDs only, use structureTree.getChildren() directly (more efficient).
   * For async DB loading, use loadChildrenTree().
   *
   * NOTE: Returns empty array in tests without ReactiveStructureTree initialized.
   *
   * @param parentId - Parent node ID, or null for root-level nodes
   * @returns Array of child Node objects in sorted order
   */
  getNodesForParent(parentId: string | null): Node[] {
    // In tests, structureTree may not be initialized
    if (!structureTree) return [];
    const cacheKey = parentId ?? '__root__';
    const childIds = structureTree.getChildren(cacheKey);
    return childIds.map((id) => this.nodes.get(id)).filter((n): n is Node => n !== undefined);
  }

  /**
   * Get parent nodes for a given node (synchronous, ReactiveStructureTree-based)
   *
   * Delegates to ReactiveStructureTree which maintains hierarchy via domain events.
   *
   * NOTE: In graph-native architecture, a node can have multiple parents via different edge types.
   * Currently this method returns the parent from the primary hierarchy only.
   *
   * NOTE: In tests without ReactiveStructureTree initialized, returns empty array.
   *
   * @param nodeId - Node ID to find parents for
   * @returns Array of parent nodes (from ReactiveStructureTree)
   */
  getParentsForNode(nodeId: string): Node[] {
    // In tests, structureTree may not be initialized
    if (!structureTree) return [];
    const parentId = structureTree.getParent(nodeId);
    if (!parentId || parentId === '__root__') return [];
    const parent = this.nodes.get(parentId);
    return parent ? [parent] : [];
  }

  /**
   * Get parent ID for a node, delegating to structureTree as the single source of truth.
   */
  getParentId(nodeId: string): string | null {
    if (!structureTree) return null;
    return structureTree.getParent(nodeId);
  }

  /**
   * A generic update of a skill that asks for the skills closest to it, and
   * holds what comes back for the toast that lists them. Returns the saved node.
   */
  private async updateComparingSkills(
    nodeId: string,
    version: number,
    update: import('$lib/services/backend-adapter').UpdateNodeInput
  ): Promise<Node> {
    const saved = await backendAdapter.updateNodeComparingSkills(nodeId, version, update);
    skillComparisons.record(nodeId, saved.node.content, saved.skillComparison);
    return saved.node;
  }

  /**
   * Persist a create, then apply the store's order keys from its reply: the new
   * edge's and any siblings' a re-spread rewrote. The reply is this client's only
   * source of those keys — its own relationship events are echo-suppressed — so
   * without it the optimistic, locally computed key would never be replaced.
   */
  private async persistCreate(
    input: import('$lib/services/backend-adapter').CreateNodeInput
  ): Promise<void> {
    const { id, placement, skillComparison } = await backendAdapter.createNode({
      ...this.withTypedFields(input),
      compareSkills: isA(input.nodeType, 'skill')
    });
    skillComparisons.record(id, input.content, skillComparison);
    // A tree read in flight leaves the new node's edge as this create placed it.
    stampChange('edge', id);
    if (placement && structureTree) {
      applyChildPlacement(structureTree, id, placement);
    }
  }

  /**
   * A create's input with the typed fields its node already holds folded into
   * `properties` under their storage names, the form a create takes them in.
   * A typed field has no home in `properties` locally, so without this a
   * create would drop it, and the backend rejects a node whose required field
   * has no value.
   *
   * A field a typed write has staged is carried too, at its current value. The
   * staged write still follows the create (see `sendPendingTypedFields()`) and
   * settles its callers' callbacks; it only runs if the create succeeds, so
   * the create cannot leave a required field to it.
   */
  private withTypedFields(
    input: import('$lib/services/backend-adapter').CreateNodeInput
  ): import('$lib/services/backend-adapter').CreateNodeInput {
    const node = this.nodes.get(input.id) as (Node & Record<string, unknown>) | undefined;
    if (!node || !hasTypedUpdate(node.nodeType)) return input;
    const typed: Record<string, unknown> = {};
    for (const field of TYPED_CORE_FIELDS[node.nodeType] ?? []) {
      const value = node[field.wire];
      if (field.readOnly || value === undefined || value === null) continue;
      typed[field.storage] = value;
    }
    if (Object.keys(typed).length === 0) return input;
    return { ...input, properties: { ...input.properties, ...typed } };
  }

  /**
   * Check if a node exists. In a reactive context this depends on the node's existence
   * only, not on its content (it reads the type map, which holds the same keys).
   */
  hasNode(nodeId: string): boolean {
    return this.nodeTypes.has(nodeId);
  }

  /**
   * True if `nodeId` is cached but was last written before the most recent
   * daemon reconnect — i.e. it may be missing a `WatchNodes` update the
   * outage window dropped (see `markPossiblyStaleAfterReconnect`). Callers
   * that hydrate a node for display (`ensureNode`, `pane-content.svelte`)
   * use this to re-confirm the cache against the backend instead of trusting
   * a cache entry that predates the gap. Returns `false` for an uncached
   * node — "stale" only describes data we are already holding.
   */
  isPossiblyStale(nodeId: string): boolean {
    if (!this.nodes.has(nodeId)) return false;
    return (this.nodeGeneration.get(nodeId) ?? 0) < this.reconnectGeneration;
  }

  /**
   * Called once per observed daemon reconnect (see the module-level
   * `onDaemonReconnect` wiring below). Does not evict or touch any cached
   * node — an already-open viewer keeps rendering its last-known content
   * with no flicker — it only advances the generation counter so
   * `isPossiblyStale` starts reporting `true` for every node cached before
   * this point, until each is individually re-confirmed.
   */
  markPossiblyStaleAfterReconnect(): void {
    this.reconnectGeneration++;
    // A tree load in flight may have been served before the gap; a load asked
    // for from now on reads afresh instead of joining it.
    this.pendingTreeLoads.clear();
  }

  /**
   * Get node count
   */
  getNodeCount(): number {
    return this.nodes.size;
  }

  /**
   * Cache-first node fetch. Returns the in-memory node if present; otherwise
   * fetches from the backend, stores it, and returns it. Returns undefined if
   * the backend returns null (node does not exist or was deleted).
   *
   * Special case: date nodes are virtual — they are created lazily in the backend
   * when their first child is saved. A brand-new date node that has never been
   * persisted will return null from the backend. Synthesize a minimal in-memory
   * node so pane-content does not mistake it for a deleted node and close the tab
   * (mirrors the same logic in doLoadChildrenTree).
   *
   * Called by pane-content before mounting any viewer so every viewer mounts
   * with the guarantee that sharedNodeStore.getNode(nodeId) is defined.
   */
  /**
   * Load a node into the store on demand, returning it (or a virtual date node,
   * or undefined). Concurrent calls for the same id are de-duplicated: a page with
   * many `[[id]]` references to the same uncached node issues ONE backend fetch,
   * not one per reference. The in-flight promise is tracked by id and cleared when
   * it settles (after which the node is cached, so later calls hit the cache).
   *
   * Cache-first, but not cache-only: a cache entry that predates the most
   * recent daemon reconnect (`isPossiblyStale`) is re-fetched rather than
   * trusted, since a `WatchNodes` outage can silently drop the update that
   * would have kept it current. The stale entry stays visible/returned by
   * `getNode` for any reader until this fetch resolves and overwrites it —
   * no eviction, no flicker.
   */
  async ensureNode(nodeId: string): Promise<Node | undefined> {
    const cached = this.nodes.get(nodeId);
    if (cached && !this.isPossiblyStale(nodeId)) return cached;

    const existing = this.inFlightEnsures.get(nodeId);
    if (existing) return existing;

    const inFlight = this.fetchAndCacheNode(nodeId).finally(() => {
      this.inFlightEnsures.delete(nodeId);
    });
    this.inFlightEnsures.set(nodeId, inFlight);
    return inFlight;
  }

  /** In-flight `ensureNode` fetches, keyed by node id (see `ensureNode`). */
  private inFlightEnsures = new Map<string, Promise<Node | undefined>>();

  private async fetchAndCacheNode(nodeId: string): Promise<Node | undefined> {
    const epoch = this.databaseEpoch;
    const fetched = await backendAdapter.getNode(nodeId);
    // ADR-053: the active database switched while this read was in flight — the
    // fetched row belongs to the previous database, so drop it instead of
    // populating the now-active store.
    if (this.databaseEpoch !== epoch) return undefined;
    if (fetched) {
      this.setNode(fetched, { type: 'database', reason: 'ensure-node' });
      return fetched;
    }

    if (isValidDateId(nodeId)) {
      const now = new Date().toISOString();
      const virtualDateNode: Node = {
        lifecycleStatus: 'active',
        id: nodeId,
        nodeType: 'date',
        content: '',
        version: 0,
        createdAt: now,
        modifiedAt: now,
        properties: {}
      };
      // database source prevents determinePersistenceBehavior from triggering an unwanted write.
      this.setNode(virtualDateNode, { type: 'database', reason: 'virtual-date-node' });
      return virtualDateNode;
    }

    return undefined;
  }

  // ========================================================================
  // Update Operations with Conflict Detection
  // ========================================================================

  /**
   * Update a node with conflict detection and source tracking
   *
   * Note: Mention relationships are automatically synced by the backend when content changes.
   * The Rust backend extracts nodespace:// mentions and maintains the node_mentions table.
   *
   * @param nodeId - ID of node to update
   * @param changes - Partial node changes to apply
   * @param source - Source of the update (viewer, database, MCP)
   * @param options - Update options (conflict detection, persistence, etc.)
   */
  updateNode(
    nodeId: string,
    changes: Partial<Node>,
    source: UpdateSource,
    options: UpdateOptions = {}
  ): void {
    const startTime = performance.now();

    // Handle isComputedField flag - automatically set skipPersistence
    if (options.isComputedField) {
      options = {
        ...options,
        skipPersistence: true
      };
    }

    // A held placeholder is not in the backend yet: edits stay local until the
    // node is complete enough to be created.
    if (
      !options.isComputedField &&
      source.type !== 'database' &&
      this.unsavedPlaceholders.has(nodeId)
    ) {
      this.applyUnsavedPlaceholderUpdate(nodeId, changes, source, options);
      return;
    }

    // ========================================================================
    // Batch Handling - Route updates through batch system if active
    // ========================================================================

    // Check if batch is active for this node
    if (this.activeBatches.has(nodeId)) {
      // Route through batch system
      this.addToBatch(nodeId, changes);

      // Auto-commit if requested
      if (options.batch?.commitImmediately) {
        this.commitBatch(nodeId);
      }
      return;
    }

    // Check if this update should create a new batch
    if (options.batch?.autoBatch) {
      this.startBatch(nodeId, options.batch.batchTimeout);
      this.addToBatch(nodeId, changes);

      // Auto-commit if requested
      if (options.batch.commitImmediately) {
        this.commitBatch(nodeId);
      }
      return;
    }

    // CRITICAL: Auto-restart batch for pattern-converted node types
    // After a batch commits, subsequent edits should ALSO be batched to maintain consistency
    // This prevents falling back to old debounced path which can cause partial content loss
    // IMPORTANT: Respect UpdateOptions - don't batch if caller explicitly skipped persistence
    const existingNode = this.nodes.get(nodeId);
    const nodeRequiresBatching = existingNode && requiresAtomicBatching(existingNode.nodeType);

    if (nodeRequiresBatching && changes.content !== undefined && !options.skipPersistence) {
      this.startBatch(nodeId, DEFAULT_BATCH_TIMEOUT_MS);
      this.addToBatch(nodeId, changes);
      return;
    }

    // ========================================================================
    // Typed core fields → typed write path
    // ========================================================================

    // A typed core field (`task.status`, `person.firstName`, …) has one home,
    // the top level, and one write path, the type's typed update. A persisting
    // write that names one — e.g. Kanban moving a card — is routed there; any
    // other changes in the same call (content, extension `properties`) carry
    // on through the generic path below. Local-only writes (database echoes,
    // skipPersistence reverts) and type conversions stay generic.
    const persists =
      !options.skipPersistence &&
      !options.markAsPersistedOnly &&
      options.persist !== false &&
      source.type !== 'database';
    const convertsType =
      changes.nodeType !== undefined && changes.nodeType !== existingNode?.nodeType;
    if (existingNode && persists && !convertsType && hasTypedUpdate(existingNode.nodeType)) {
      const nodeType = existingNode.nodeType as TypedNodeType;
      const typedKeys = typedCoreKeys(nodeType);
      const typed: Record<string, unknown> = {};
      const rest: Record<string, unknown> = {};
      for (const [key, value] of Object.entries(changes)) {
        (typedKeys.includes(key) ? typed : rest)[key] = value;
      }
      if (Object.keys(typed).length > 0) {
        // The persist callbacks belong to the typed half — the caller's
        // intent (e.g. a Kanban move) is the typed field — so a mixed write
        // fires each callback once, not once per half.
        this.updateTypedNode(nodeId, nodeType, typed, source, {
          onPersistSuccess: options.onPersistSuccess,
          onPersistError: options.onPersistError
        });
        if (Object.keys(rest).length === 0) return;
        changes = rest as Partial<Node>;
        options = { ...options, onPersistSuccess: undefined, onPersistError: undefined };
      }
    }

    // ========================================================================
    // Normal Update Flow (No Batching)
    // ========================================================================

    // Whether this call actually performed an update. The `finally` below
    // records timing metrics, but a call that returns early performed no work
    // and must not contribute a sample — see `recordMetric`.
    let didUpdate = false;

    try {
      // Get existing node
      const existingNode = this.nodes.get(nodeId);
      if (!existingNode) {
        log.warn(`Cannot update non-existent node: ${nodeId}`);
        return;
      }

      // A change the daemon reported (an event for a node already held, relayed as a
      // partial update) is confirmed state, not an edit of this client's.
      if (source.type === 'database' && !options.isComputedField) {
        const base = this.state.getConfirmed(nodeId) ?? existingNode;
        const mergedProps = changes.properties
          ? options.replaceProperties
            ? changes.properties
            : mergeProperties(base.properties, changes.properties)
          : base.properties;
        const reported: Node = {
          ...base,
          ...changes,
          ...(changes.properties ? { properties: mergedProps } : {}),
          ...(changes.properties
            ? promoteTypedFields(changes.nodeType ?? base.nodeType, changes.properties, mergedProps)
            : {})
        };
        this.applyDaemonNode(reported);
        const applied = this.nodes.get(nodeId) ?? reported;
        this.notifySubscribers(nodeId, applied, source);
        this.notifyRemoteApplied(reported);
        this.metrics.updateCount++;
        didUpdate = true;
        if (this.determinePersistenceBehavior(source, options, changes).shouldMarkAsPersisted) {
          this.persistedNodeIds.add(nodeId);
        }
        return;
      }

      // Apply the edit optimistically as a pending patch. A flat `properties` patch is
      // merged one level into whatever the properties are when read (so a partial write
      // doesn't drop sibling keys, and a remote change to another key shows through), and
      // its type-specific fields are promoted to the top level — mirroring what the
      // backend's `node_to_typed_value` does on the round-trip response. Without this,
      // viewers reading top-level fields (e.g. ai-chat's `model`/`messages`) stay stale
      // until the RPC resolves, making the UI appear to hang.
      //
      // A write that nothing will acknowledge (a computed-field preview, skipped
      // persistence) is a local-only patch: the next newer node the daemon reports for
      // the id supersedes it.
      const persistBehavior = this.determinePersistenceBehavior(source, options, changes);
      const willWrite =
        persistBehavior.shouldPersist &&
        !options.isComputedField &&
        (source.type !== 'viewer' ||
          'content' in changes ||
          (changes.nodeType !== undefined && changes.nodeType !== existingNode.nodeType) ||
          'properties' in changes) &&
        !this.activeBatches.has(nodeId);
      const patch = this.state.addPatch(
        nodeId,
        { ...changes, modifiedAt: new Date().toISOString() },
        { replaceProperties: options.replaceProperties, localOnly: !willWrite }
      );
      this.refresh(nodeId);
      const updatedNode = this.nodes.get(nodeId)!;
      this.notifySubscribers(nodeId, updatedNode, source);

      log.debug(`Node updated: ${nodeId}, type: ${this.determineUpdateType(changes)}`);

      // Update metrics
      this.metrics.updateCount++;
      didUpdate = true;

      // Phase 2.4: Persist to database (unless skipped)
      // IMPORTANT: For viewer-sourced updates:
      // - Structural changes persist immediately
      // - Content changes persist in debounced mode
      // This ensures hierarchy operations work while debouncing rapid typing
      if (persistBehavior.shouldPersist) {
        // All real nodes (even blank) should be persisted
        // FOREIGN KEY validation is handled by persistence coordinator dependencies
        // Structural changes (sibling ordering) are now handled via backend moveNode()

        // Smart routing via plugin system supports type-specific properties
        // Type-specific updaters route to node-specific methods (updateTaskNode, etc.)
        // The persistence whitelist now includes type-specific property changes
        const isStructuralChange = false; // Structural changes now handled via backend moveNode()
        const isContentChange = 'content' in changes;
        // A VALUE comparison, not mere presence: `updateNodeContent` always
        // bundles the current (unchanged) nodeType alongside content on every
        // keystroke (see reactive-node-service.svelte.ts), so an in-flight
        // slash-command type conversion can't race a content update and get
        // silently reverted. Treating that presence alone as "changing type"
        // forced immediate (non-debounced) persistence on every keystroke,
        // which raced the broadcast against the next keystroke and produced
        // spurious "conflicted with a remote change" toasts + content
        // corruption under fast typing. Only a genuine type change should
        // skip the debounce.
        const isNodeTypeChange =
          'nodeType' in changes && changes.nodeType !== existingNode.nodeType;
        const isPropertyChange = 'properties' in changes;
        // Typed core fields never reach this point for a persisting write —
        // they were routed to `updateTypedNode()` above.
        const shouldPersist =
          source.type !== 'viewer' ||
          isStructuralChange ||
          isContentChange ||
          isNodeTypeChange ||
          isPropertyChange;

        // Do NOT check isPlaceholder here - that's a UI-only concept
        // Real nodes created by user actions (Enter key) should persist even if blank
        // Only BaseNodeViewer's viewer-local placeholder should be unpersisted

        // CRITICAL: Skip persistence if batch is active for this node
        // The batch will handle persistence atomically when committed
        const hasBatchActive = this.activeBatches.has(nodeId);

        if (shouldPersist && !hasBatchActive) {
          // Delegate to PersistenceCoordinator for coordinated persistence
          // Use debounced mode for content changes (typing), immediate for structural changes
          const dependencies: Array<string | (() => Promise<void>)> = [];

          // Parent/container relationships are now managed via graph edges in the backend
          // Sibling ordering is now managed via fractional position IDs in the backend
          // No frontend foreign key dependency tracking needed

          // Add any additional dependencies from options
          if (options.persistenceDependencies) {
            dependencies.push(...options.persistenceDependencies);
          }

          // Capture handle to catch cancellation errors
          // CRITICAL: For content updates, we must read CURRENT state at execution time,
          // not the stale state captured when persist() was called.
          // This prevents race conditions where rapid typing causes earlier states to overwrite later ones.
          const changedFields = Object.keys(changes);
          // Capture non-content fields (e.g. nodeType) at schedule time.
          // Content is intentionally re-read at execute time to get latest typed value,
          // but nodeType must be captured now — a daemon event can overwrite the store before execution.
          const capturedNonContentFields: Record<string, unknown> = {};
          for (const field of changedFields) {
            if (field !== 'content') {
              capturedNonContentFields[field] = (changes as unknown as Record<string, unknown>)[
                field
              ];
            }
          }
          // Content is re-read at execution time, so a later write that also
          // carries content replaces this one while it waits. A write that
          // changes anything else carries a change no later write re-sends,
          // so nothing replaces it (see `PersistOptions.collapseKey`).
          // `nodeType` rides along unchanged on every keystroke; only a
          // genuine change counts.
          const changesOtherFields = Object.entries(capturedNonContentFields).some(
            ([field, value]) =>
              field === 'properties' ||
              value !== (existingNode as unknown as Record<string, unknown>)[field]
          );
          const collapseKey = changesOtherFields
            ? `node-fields:${++this.uniqueWriteKeyCounter}`
            : 'content';

          // Captured at schedule time alongside the other options above —
          // `options` itself doesn't change, but naming it here keeps it next
          // to the rest of what this closure reads from the outer scope.
          const onPersistError = options.onPersistError;
          const onPersistSuccess = options.onPersistSuccess;

          // Set from inside the closure below when an OCC (version-conflict)
          // error has already raised its own specific `version-mismatch`
          // notification, so the outer `handle.promise.catch()` can skip
          // piling a second, generic `write-failure` one on top. Can't just
          // re-check `isVersionConflict` on the outer catch's `err`: the
          // closure re-throws `error` (`dbError instanceof Error ? dbError :
          // new Error(String(dbError))`), which for a plain-object
          // CommandError (the real shape errors cross the Tauri/gRPC
          // boundary in — see `isVersionConflict`'s own doc comment) is NOT
          // `instanceof Error`, so it gets wrapped in a fresh generic `Error`
          // that has lost the `.code`/`.conflictData` shape entirely by the
          // time it reaches the outer catch. Same fix `deleteNode()` already
          // applies for its analogous `subtreeAccessDeniedAlreadyNotified`.
          let occConflictAlreadyNotified = false;

          const handle = PersistenceCoordinator.getInstance().persist(
            nodeId,
            async () => {
              try {
                // All real nodes (even blank) should be persisted
                // No placeholder checks here - viewer-local placeholder never enters this code path

                // Check if node has been persisted - use in-memory tracking to avoid database query
                const isPersistedToDatabase = this.persistedNodeIds.has(nodeId);

                if (isPersistedToDatabase) {
                  // CRITICAL: Read current node state at execution time, not capture time
                  // This ensures we persist the latest content, not stale content from when persist() was called
                  // Typed fields a superseded typed write left pending go
                  // first — see `sendPendingTypedFields()`. A conflict there
                  // has already been reported and leaves this write's version
                  // stale too, so it does not send — and tells its caller so,
                  // since its own change never reached the server.
                  if ((await this.sendPendingTypedFields(nodeId)) === 'conflict') {
                    this.dropPatches(nodeId, [patch]);
                    onPersistError?.(
                      new Error(`Update for node ${nodeId} skipped after a version conflict`)
                    );
                    return;
                  }

                  let currentNode = this.nodes.get(nodeId);
                  if (!currentNode) {
                    log.warn(
                      `Node ${nodeId} no longer exists in store, skipping update persistence`
                    );
                    return;
                  }

                  // CRITICAL: Wait for any move this UPDATE must follow.
                  // Move operations (indent/outdent) increment the version in the backend.
                  // If we UPDATE before the move completes, we'll have a version mismatch.
                  const movesAhead = this.movesAhead(nodeId);
                  if (movesAhead) {
                    await movesAhead;
                    // Re-read current node to get updated version after move
                    const refreshedNode = this.nodes.get(nodeId);
                    if (refreshedNode) {
                      currentNode = refreshedNode;
                    }
                  }

                  // Build updatePayload: content from current store state (latest typed value),
                  // all other fields from captured values at schedule time (immune to daemon-event overwrites).
                  const updatePayload: Record<string, unknown> = { ...capturedNonContentFields };
                  if (changedFields.includes('content')) {
                    updatePayload['content'] = currentNode.content;
                  }

                  // Get current node version for optimistic concurrency control
                  const currentVersion = currentNode?.version ?? 1;

                  // Debug: Log version being sent
                  const shortNodeId = nodeId.substring(0, 8);
                  const contentPreview =
                    'content' in updatePayload
                      ? `"${String(updatePayload.content).substring(0, 20)}"`
                      : '(no content)';
                  log.debug(
                    `[UPDATE] ${shortNodeId}: sending version=${currentVersion}, ` +
                      `content=${contentPreview}`
                  );

                  try {
                    // Capture the updated node to get the new version from the
                    // backend, preventing version conflicts on subsequent updates.
                    // Typed core fields go through `updateTypedNode()` instead;
                    // this path carries content, type conversions and extension
                    // `properties`.
                    // A skill's rename asks for the skills closest to it, once
                    // per persisted save: this write runs after the debounce
                    // that collapses the keystrokes.
                    const updatedNodeFromBackend: Node | null =
                      isA(currentNode.nodeType, 'skill') && 'content' in updatePayload
                        ? await this.updateComparingSkills(nodeId, currentVersion, updatePayload)
                        : await backendAdapter.updateNode(nodeId, currentVersion, updatePayload);
                    if ('content' in updatePayload) this.notifyContentPersisted(nodeId);

                    // The reply is confirmed state: the backend's version and its typed
                    // fields (`node_to_typed_value` promotes type-specific fields —
                    // ai-chat's `provider`/`model`, task's `status`/`priority` — from the
                    // namespaced storage shape to top-level fields on the reply, so
                    // viewers reading them see them at once). This write's patch is
                    // dropped; a patch a later write added keeps showing over the reply.
                    const oldVersion = this.nodes.get(nodeId)?.version;
                    this.acknowledge(nodeId, updatedNodeFromBackend, [patch]);
                    log.debug(
                      `[UPDATE] ${shortNodeId}: success, version ${oldVersion} -> ${updatedNodeFromBackend?.version}`
                    );
                  } catch (updateError) {
                    // If UPDATE fails because node doesn't exist, try CREATE instead
                    // This handles cases where persistedNodeIds is out of sync (page reload, database reset)
                    // Match various error message formats for "node not found"
                    const errorMsg =
                      updateError instanceof Error ? updateError.message.toLowerCase() : '';
                    const isNodeNotFound =
                      errorMsg.includes('not found') ||
                      errorMsg.includes('does not exist') ||
                      errorMsg.includes('nodenotfound');

                    if (updateError instanceof Error && isNodeNotFound) {
                      log.warn(
                        `Node ${nodeId} not found in database, creating instead of updating (error: ${updateError.message})`
                      );
                      const updateFallbackInput: import('$lib/services/backend-adapter').CreateNodeInput =
                        {
                          id: currentNode.id,
                          nodeType: currentNode.nodeType,
                          content: currentNode.content,
                          properties: currentNode.properties,
                          mentions: currentNode.mentions,
                          parentId: this.getParentId(nodeId),
                          insertPosition: null
                        };
                      await this.persistCreate(updateFallbackInput);
                      this.persistedNodeIds.add(nodeId); // Now it's persisted
                    } else {
                      // Re-throw other errors
                      throw updateError;
                    }
                  }
                } else {
                  // Node doesn't exist yet (was a placeholder or new node)
                  // CRITICAL: Read current node state at execution time
                  const currentNode = this.nodes.get(nodeId);
                  if (!currentNode) {
                    log.warn(
                      `Node ${nodeId} no longer exists in store, skipping create persistence`
                    );
                    return;
                  }
                  const covered = this.createCoveredPatches(nodeId);
                  const updatePathCreateInput: import('$lib/services/backend-adapter').CreateNodeInput =
                    {
                      id: currentNode.id,
                      nodeType: currentNode.nodeType,
                      content: currentNode.content,
                      properties: currentNode.properties,
                      mentions: currentNode.mentions,
                      parentId: this.getParentId(nodeId),
                      insertPosition: null
                    };
                  await this.persistCreate(updatePathCreateInput);
                  this.persistedNodeIds.add(nodeId); // Track as persisted

                  // The created node, with its version, is confirmed state; the patches
                  // the create carried are acknowledged.
                  const createdNode = await backendAdapter.getNode(nodeId);
                  this.acknowledge(nodeId, createdNode, covered);
                }

                // Typed fields staged while the node awaited its create go out now — see `sendPendingTypedFields()`.
                await this.sendPendingTypedFields(nodeId);
                onPersistSuccess?.();
              } catch (dbError) {
                const error = dbError instanceof Error ? dbError : new Error(String(dbError));

                // Check if this is a VERSION_CONFLICT error (daemon OCC)
                const occError = isVersionConflict(dbError) ? dbError : null;
                // Check if this is a PLAY_RULE_REJECTED error (ADR-060 §2
                // invariant reject action) — structurally the same "this
                // specific write did not take effect" category as OCC, but
                // with no server-side state to hydrate from (unlike OCC,
                // nothing changed server-side — the write was vetoed before
                // it ever committed), so it needs none of the OCC branch's
                // resync machinery, just the rule's own message surfaced.
                const playRuleRejectedError = isPlayRuleRejected(dbError) ? dbError : null;

                // Suppress expected errors in in-memory test mode
                if (shouldLogDatabaseErrors()) {
                  log.error(`Database write failed for node ${nodeId}:`, {
                    error,
                    fullError: dbError
                  });
                }

                // Always track errors in test environment for verification
                this.trackErrorIfTesting(error);

                // The write failed: its patch goes, and readers see confirmed state
                // with the patches that remain. No snapshot is read or compared.
                this.dropPatches(nodeId, [patch]);
                this.metrics.rollbackCount++;

                if (occError) {
                  log.warn(
                    `OCC conflict for node ${nodeId}: ` +
                      `expected v${occError.conflictData.expected}, got v${occError.conflictData.actual}`
                  );

                  // Writes queued behind the failing one would send the same stale
                  // version; they are cancelled and their patches dropped with them.
                  PersistenceCoordinator.getInstance().clearQueued(nodeId);

                  const currentNode = occError.conflictData.current_node
                    ? normalizeNodeData(occError.conflictData.current_node)
                    : null;

                  if (currentNode) {
                    // The daemon's current node is confirmed state; the notification
                    // below reports the conflict.
                    this.applyDaemonNode(currentNode, false);
                    this.persistedNodeIds.add(nodeId);
                    const applied = this.nodes.get(nodeId);
                    if (applied) {
                      this.notifySubscribers(nodeId, applied, {
                        type: 'database',
                        reason: 'occ-resync'
                      });
                    }
                    this.notifyRemoteApplied(currentNode);
                  } else {
                    this.resyncNodeFromServer(nodeId).catch((resyncError) => {
                      log.error(`Failed to resync after OCC error for node ${nodeId}:`, resyncError);
                    });
                  }

                  conflictNotifications.add({
                    nodeId,
                    message: CONFLICT_MESSAGE['version-mismatch'],
                    conflictType: 'version-mismatch'
                  });
                  occConflictAlreadyNotified = true;
                } else if (playRuleRejectedError) {
                  // A synchronous invariant rule vetoed this write (ADR-060
                  // §2). Nothing changed server-side — dropping this write's
                  // patch above already shows the confirmed value again, and
                  // that alone is sufficient here (unlike OCC, there is no
                  // authoritative `current_node` to hydrate from, and none
                  // is needed: the confirmed state IS the correct state). Only the toast differs from the generic
                  // write-failure case: the rejecting rule's own
                  // author-supplied message, not a generic one.
                  log.warn(
                    `Play rule rejected update for node ${nodeId}: ` +
                      playRuleRejectedError.conflictData.message
                  );
                  conflictNotifications.add({
                    nodeId,
                    message: playRuleRejectedError.conflictData.message,
                    conflictType: 'play-rule-rejected'
                  });
                  occConflictAlreadyNotified = true;
                } else if (onPersistError) {
                  // Non-OCC failure (network error, validation error, daemon offline,
                  // etc.): the write never landed server-side. Dropping its patch
                  // above already shows the confirmed value again; `onPersistError`
                  // lets the caller that made this write correct its own state
                  // (see kanban-view.svelte's `moveCard`) with no server round-trip.
                  onPersistError(error);
                }

                throw error; // Re-throw to mark operation as failed in coordinator
              }
            },
            {
              mode:
                isStructuralChange || isPropertyChange || isNodeTypeChange
                  ? 'immediate'
                  : 'debounce',
              dependencies: dependencies.length > 0 ? dependencies : undefined,
              collapseKey
            }
          );

          // Handle cancellation errors (expected when operations are superseded)
          handle.promise.catch((err) => {
            if (err instanceof OperationCancelledError) {
              // A newer write replaced this one before it ran; its patch has nothing
              // left to acknowledge, so it goes (a later patch sets the same fields).
              this.dropPatches(nodeId, [patch]);
              return;
            }
            // An OCC error or a PlayRuleRejected error already raised its own
            // specific notification (version-mismatch / play-rule-rejected)
            // inside the persistence closure's own catch above (see
            // `occConflictAlreadyNotified`'s declaration for why this is a
            // captured flag rather than re-deriving it from `err` via
            // `isVersionConflict`/`isPlayRuleRejected` — the re-thrown `err`
            // has already lost the shape those checks need).
            if (occConflictAlreadyNotified) return;
            // Surface non-OCC write failures visibly so users know their change didn't save
            conflictNotifications.add({
              nodeId,
              message: CONFLICT_MESSAGE['write-failure'],
              conflictType: 'write-failure'
            });
          });
        }
      }
    } catch (error) {
      log.error(`Error updating node ${nodeId}:`, error);
      throw error;
    } finally {
      // Only time work that happened. Recording a skipped call would time a
      // failed `Map` lookup and fold it into the average of real updates.
      if (didUpdate) {
        this.recordMetric(performance.now() - startTime);
      }
    }
  }

  /**
   * Batch update multiple nodes
   */
  updateNodes(
    updates: Array<{ nodeId: string; changes: Partial<Node> }>,
    source: UpdateSource,
    options: UpdateOptions = {}
  ): void {
    for (const { nodeId, changes } of updates) {
      this.updateNode(nodeId, changes, source, options);
    }
  }

  /**
   * Set a node (create or replace).
   *
   * Returns whether the update was actually applied to the store. `false`
   * means a daemon node was older than the confirmed one and was dropped — the caller
   * must not treat that as success. Callers that
   * re-trigger a CREATE by re-calling `setNode` (indent/outdent's
   * not-yet-persisted optimization — see `reactive-node-service.svelte.ts`)
   * check this return value rather than assuming the re-trigger landed.
   */
  setNode(rawNode: Node, source: UpdateSource, skipPersistence = false): boolean {
    // Normalize typed node shapes (e.g. AiChatNode) whenever data arrives from
    // the backend so the store always holds the typed shape, not raw wire data.
    const node = source.type === 'database' ? normalizeNodeData(rawNode) : rawNode;

    const isNewNode = !this.persistedNodeIds.has(node.id);

    // Track hierarchy changes for logging
    // New nodes trigger hierarchy change, content-only updates do not
    const existingNode = this.nodes.get(node.id);
    const isHierarchyChange = !existingNode;

    const options: UpdateOptions = { skipPersistence };
    const persistBehaviorForSet = this.determinePersistenceBehavior(source, options);

    if (source.type === 'database') {
      // A node the daemon reported is confirmed state. It always applies unless its
      // version is lower than the confirmed one: whether the node is being edited, or
      // has a write in flight, plays no part. A field this client's pending patch also
      // sets is surfaced as a conflict by `applyDaemonNode`, and keeps showing the
      // pending value until the patch settles.
      if (!this.applyDaemonNode(node)) {
        log.debug(`setNode: dropped an older snapshot of ${node.id}`, {
          incoming: node.version,
          confirmed: this.state.getConfirmed(node.id)?.version
        });
        // A database event for a node already held implies it exists server-side.
        if (existingNode) this.persistedNodeIds.add(node.id);
        return false;
      }
      this.notifySubscribers(node.id, this.nodes.get(node.id) ?? node, source);
      this.notifyRemoteApplied(node);
    } else {
      // A local set: this client's own node (a create, or a whole-node replace) is an
      // unacknowledged patch until the daemon confirms it.
      const willWrite =
        persistBehaviorForSet.shouldPersist && (source.type !== 'viewer' || isNewNode);
      this.state.addPatch(node.id, { ...node }, { localOnly: !willWrite });
      this.refresh(node.id);
      this.notifySubscribers(node.id, this.nodes.get(node.id) ?? node, source);
    }

    if (isHierarchyChange) {
      log.debug(`Hierarchy change for node: ${node.id}`);
    }


    const { shouldMarkAsPersisted } = this.determinePersistenceBehavior(source, options);

    // Mark as persisted if explicitly requested or loaded from backend
    if (shouldMarkAsPersisted) {
      this.persistedNodeIds.add(node.id);
    }

    // Phase 2.4: Persist to database
    // IMPORTANT: For NEW nodes from viewer, persist immediately (including blank nodes!)
    // For UPDATES from viewer, skip persistence - BaseNodeViewer handles with debouncing
    // This ensures createNode() persistence works while avoiding duplicate writes on updates
    //
    // Phase 1: Eliminate ephemeral nodes during editing
    // - Only skip persistence when explicitly requested via skipPersistence flag
    // - This flag is ONLY true for initial viewer placeholder (when no children exist)
    // - All other blank nodes (created via Enter key, etc.) persist immediately
    const persistBehavior = this.determinePersistenceBehavior(source, options);
    if (persistBehavior.shouldPersist) {
      const shouldPersist = source.type !== 'viewer' || isNewNode;

      if (shouldPersist) {
        // No placeholder checks - all real nodes should be persisted

        // Delegate to PersistenceCoordinator
        // CRITICAL FIX: Track InsertPosition.After sibling as dependency to prevent race conditions
        // When creating a node with After(siblingId), the referenced sibling MUST exist in DB first
        // Otherwise backend fails with "Node 'xyz' does not exist"
        const dependencies: Array<string | (() => Promise<void>)> = [];

        // If this node inserts After a sibling, wait for that sibling to be persisted first
        const insertPos = (node as Node & { insertPosition?: InsertPosition | null })
          .insertPosition;
        const afterSiblingId = insertPos?.type === 'after' ? insertPos.siblingId : undefined;
        if (afterSiblingId && !this.persistedNodeIds.has(afterSiblingId)) {
          dependencies.push(afterSiblingId);
        }

        // Always persist the full node including content
        // Real nodes (even with only syntax like "## ") must include content field for backend validation
        // The old code stripped content for "placeholder" header nodes, but now all user-created nodes
        // should persist with their full content, even if it's just syntax

        // Capture handle to catch cancellation errors
        // CRITICAL: Only capture the node ID, not the node object itself.
        // The operation closure must read CURRENT state from this.nodes at execution time,
        // not the stale state captured when persist() was called.
        // This prevents race conditions where rapid typing causes earlier states to overwrite later ones.
        const nodeId = node.id;
        const handle = PersistenceCoordinator.getInstance().persist(
          nodeId,
          async () => {
            let covered: Patch[] = [];
            try {
              // CRITICAL: Read current node state at execution time, not capture time
              // This ensures we persist the latest content, not stale content from when persist() was called
              // The write sends the node as it is now: it covers every patch held now
              // (except typed fields staged for their own update).
              covered = this.createCoveredPatches(nodeId);
              let currentNode = this.nodes.get(nodeId);
              if (!currentNode) {
                log.warn(`Node ${nodeId} no longer exists in store, skipping persistence`);
                return;
              }

              // Check if node has been persisted - use in-memory tracking to avoid database query
              const isPersistedToDatabase = this.persistedNodeIds.has(nodeId);
              if (isPersistedToDatabase) {
                // CRITICAL: Wait for any move this UPDATE must follow.
                // Move operations (indent/outdent) increment the version in the backend.
                // If we UPDATE before the move completes, we'll have a version mismatch.
                const movesAhead = this.movesAhead(nodeId);
                if (movesAhead) {
                  await movesAhead;
                  // Re-read current node to get updated version after move
                  const refreshedNode = this.nodes.get(nodeId);
                  if (refreshedNode) {
                    currentNode = refreshedNode;
                  }
                }

                try {
                  // Get current version for optimistic concurrency control.
                  const currentVersion = this.computeOccVersionForUpdate(nodeId);
                  const updatedFromBackend = await backendAdapter.updateNode(
                    nodeId,
                    currentVersion,
                    currentNode
                  );
                  // Sync the backend-assigned version AND typed fields into the
                  // local node. `node_to_typed_value` (the backend's single
                  // flattening authority) promotes type-specific fields — ai-chat's
                  // `provider`/`model`, task's `status`/`priority`, etc. — from the
                  // namespaced storage shape to genuinely top-level fields on this
                  // response. The optimistic write above sent the UN-flattened
                  // `{ properties: {...} }` shape client-side (matching storage, not
                  // the wire contract), so the local node's top-level typed fields —
                  // read directly by viewers like AiChatNativeNodeViewer's
                  // `node?.provider` — never got corrected to match. Previously only
                  // `.version` was synced here, so e.g. an ai-chat model selection
                  // persisted correctly server-side but the local node never
                  // observed `provider`/`model` becoming defined, leaving the UI
                  // stuck on "Choose a model to get started" even after the write
                  // succeeded.
                  //
                  // Spread the response over the local node so every
                  // type-specific top-level field is corrected, but scope the
                  // patch: apply a field from the response only if the local
                  // node's current value for it still matches `currentNode` —
                  // the pre-RPC snapshot this write's request was actually
                  // built from. `currentNode` here IS the full payload this
                  // write sent, so "still matches" covers both "this write
                  // changed it" (response reflects this write's own value)
                  // and "nothing changed it" (safe to take the backend's
                  // value, including a newly-promoted typed field where both
                  // sides are `undefined`). If a user (or another in-flight
                  // write, e.g. a second Kanban move on the same node fired
                  // before this RPC resolved) changed a field this write
                  // never touched while this request was in flight, the
                  // field no longer matches `currentNode` and is left alone —
                  // otherwise this response's stale value would clobber the
                  // newer one (mirrors the equivalent, already-fixed clobber
                  // class in `updateNode()`'s success handler). `content` and
                  // `properties` keep their own special-case handling;
                  // `version` is always applied — every response's version is
                  // the latest authoritative one, needed for the next
                  // write's OCC check regardless of which fields it touches.
                  // `properties` is compared shallowly since callers replace
                  // it wholesale rather than patching individual keys.
                  //
                  // Comparing against a SINGLE `currentNode` snapshot (rather
                  // than tracking per-field ownership) is safe only because
                  // `PersistenceCoordinator` (`persist()`, this closure's
                  // caller) executes at most one real RPC per node at a
                  // time — a second `setNode()` write for the same node
                  // while this one is executing collapses into a single
                  // queued slot and only starts once this write's response
                  // has already been applied here. A future change that let
                  // two RPCs for the same node race concurrently would need
                  // this comparison to also account for that, not just
                  // compare against the one snapshot (mirrors the identical
                  // invariant `updateNode()`'s own success handler relies
                  // on).
                  this.acknowledge(nodeId, updatedFromBackend, covered);
                } catch (updateError) {
                  // If UPDATE fails because node doesn't exist, try CREATE instead
                  const errorMessage =
                    updateError instanceof Error
                      ? updateError.message.toLowerCase()
                      : String(updateError).toLowerCase();
                  const isNodeNotFound =
                    errorMessage.includes('nodenotfound') ||
                    errorMessage.includes('not found') ||
                    errorMessage.includes('does not exist');

                  if (isNodeNotFound) {
                    log.warn(
                      `Node ${nodeId} not found in database, creating instead of updating (error: ${errorMessage})`
                    );
                    const fallbackCreateInput: import('$lib/services/backend-adapter').CreateNodeInput =
                      {
                        id: currentNode.id,
                        nodeType: currentNode.nodeType,
                        content: currentNode.content,
                        properties: currentNode.properties,
                        mentions: currentNode.mentions,
                        parentId: this.getParentId(nodeId),
                        insertPosition: null
                      };
                    await this.persistCreate(fallbackCreateInput);
                    this.persistedNodeIds.add(nodeId);
                  } else {
                    throw updateError;
                  }
                }
              } else {
                const nodeWithInsertPos = currentNode as Node & {
                  insertPosition?: InsertPosition | null;
                };
                if (
                  nodeWithInsertPos.insertPosition?.type === 'after' &&
                  nodeWithInsertPos.insertPosition.siblingId
                ) {
                  const siblingId = nodeWithInsertPos.insertPosition.siblingId;
                  const currentParentId = this.getParentId(nodeId);
                  if (this.shouldClearStaleInsertAfter(siblingId, currentParentId)) {
                    log.debug(
                      `[CREATE] Clearing stale insertPosition.after for ${nodeId.substring(0, 8)}: ` +
                        `sibling ${siblingId.substring(0, 8)} reports a ` +
                        `different parent via structureTree (structureTree parent=${currentParentId?.substring(0, 8) ?? 'null'})`
                    );
                    nodeWithInsertPos.insertPosition = { type: 'end' };
                  }
                }

                // Derive parent from structureTree (single source of truth for hierarchy)
                const createInput: import('$lib/services/backend-adapter').CreateNodeInput = {
                  id: currentNode.id,
                  nodeType: currentNode.nodeType,
                  content: currentNode.content,
                  properties: currentNode.properties,
                  mentions: currentNode.mentions,
                  parentId: this.getParentId(nodeId),
                  insertPosition: nodeWithInsertPos.insertPosition ?? null
                };
                await this.persistCreate(createInput);
                this.persistedNodeIds.add(nodeId); // Track as persisted

                // CRITICAL: Fetch the created node to get its version from backend
                // This prevents version conflicts on subsequent updates
                const createdNode = await backendAdapter.getNode(nodeId);
                this.acknowledge(nodeId, createdNode, covered);
              }
              // Typed fields staged while the node awaited its create go out now — see `sendPendingTypedFields()`.
              await this.sendPendingTypedFields(nodeId);
            } catch (dbError) {
              // Properly stringify Tauri errors which come as plain objects
              const errorMessage =
                dbError instanceof Error
                  ? dbError.message
                  : typeof dbError === 'object' && dbError !== null
                    ? JSON.stringify(dbError)
                    : String(dbError);
              const error = dbError instanceof Error ? dbError : new Error(errorMessage);

              // Suppress expected errors in in-memory test mode
              if (shouldLogDatabaseErrors()) {
                log.error(`Database write failed for node ${node.id}:`, errorMessage);
              }

              // Always track errors in test environment for verification
              this.trackErrorIfTesting(error);

              // A node the daemon confirmed goes back to its confirmed value; a create
              // that failed has none to go back to, so its patches stay.
              if (this.state.getConfirmed(nodeId)) this.dropPatches(nodeId, covered);

              throw error; // Re-throw to mark operation as failed in coordinator
            }
          },
          {
            // Use debounce mode for new viewer nodes to coalesce rapid updates.
            // This allows indent/outdent to update structureTree BEFORE the CREATE fires,
            // enabling single-transaction create-with-correct-parent instead of CREATE + MOVE.
            // The indentNode function checks isNodePersisted() and handles unpersisted nodes
            // by updating structureTree and re-triggering setNode (cancelling the previous pending CREATE).
            mode: source.type === 'viewer' && isNewNode ? 'debounce' : 'immediate',
            dependencies: dependencies.length > 0 ? dependencies : undefined
          }
        );

        // Handle cancellation errors (expected when operations are superseded)
        handle.promise.catch((err) => {
          if (err instanceof OperationCancelledError) {
            // Operation was cancelled by a newer operation - this is expected
            return;
          }
          // Unlike updateNode()/deleteNode()/updateTypedNode(), this closure's
          // own `catch (dbError)` above has no OCC-specific branch — it never
          // raises a version-mismatch notification of its own for this write
          // to duplicate, so there is nothing here to skip. (An
          // `isVersionConflict(err)` guard mirroring those other call sites
          // used to sit here; removed as dead code — it could never match
          // anyway, since the closure re-throws a generic wrapped `Error`
          // that has already lost the original error's shape, and even if it
          // had matched, there was no earlier notification to avoid
          // duplicating.) Every failure this write can produce, OCC
          // conflicts included, surfaces through the generic notification
          // below — confirmed by test, not just this comment.
          //
          // PlayRuleRejected audit: this closure DOES call
          // `backendAdapter.updateNode` (for an already-persisted node) and
          // `backendAdapter.createNode` (for a new one), so a PlayRuleRejected
          // error is structurally reachable here — same as OCC. Deliberately
          // NOT given its own branch, for the identical reason OCC isn't: the
          // closure's own `catch (dbError)` re-wraps whatever it re-throws
          // via `dbError instanceof Error ? dbError : new Error(String(dbError))`,
          // stripping `.code`/`.conflictData` before it ever reaches here, so
          // there would be nothing left to branch on even if this were
          // special-cased. Fixing that would mean restructuring this
          // closure's own catch (mirroring `updateNode()`'s/`updateTypedNode()`'s),
          // which is a larger, separately-scoped change than this generic
          // fallback warrants — a PlayRuleRejected failure through this path
          // still surfaces visibly, just with the generic write-failure text
          // rather than the rule's own message.
          conflictNotifications.add({
            nodeId,
            message: CONFLICT_MESSAGE['write-failure'],
            conflictType: 'write-failure'
          });
        });
      }
    }

    return true;
  }

  /**
   * Batch set multiple nodes (optimized for bulk loading)
   *
   * This method adds multiple nodes to the store in a single operation,
   * triggering only ONE subscriber notification cycle instead of N separate cycles.
   *
   * Performance benefits:
   * - Single "hierarchy change" log instead of N logs
   * - One wildcard subscriber notification instead of N
   * - Reduced reactive update overhead
   *
   * @param nodes - Array of nodes to add
   * @param source - Source of the batch operation
   * @param skipPersistence - Skip database persistence (default: false)
   */
  batchSetNodes(nodes: Node[], source: UpdateSource, skipPersistence = false): void {
    if (nodes.length === 0) return;

    // Start batching notifications
    this.isBatchingNotifications = true;
    this.batchedNotifications.clear();

    // Track if any node is a hierarchy change
    let hasHierarchyChanges = false;

    // Normalize typed node shapes from the backend before storing
    const normalizedNodes = source.type === 'database' ? nodes.map(normalizeNodeData) : nodes;

    // Add all nodes to the store
    for (const node of normalizedNodes) {
      const existingNode = this.nodes.get(node.id);

      const isHierarchyChange = !existingNode;

      if (source.type === 'database') {
        // Daemon data is confirmed state and applies under the version rule, whether or
        // not the node is being edited (see setNode).
        if (!this.applyDaemonNode(node)) {
          if (existingNode) this.persistedNodeIds.add(node.id);
          continue;
        }
        this.notifyRemoteApplied(node);
      } else {
        // `batchSetNodes` writes nothing to the daemon, so a node set here by a local
        // source is a local-only patch.
        this.state.addPatch(node.id, { ...node }, { localOnly: true });
        this.refresh(node.id);
      }

      if (isHierarchyChange) {
        hasHierarchyChanges = true;
      }

      // Defer notification - collect for batch
      this.batchedNotifications.set(node.id, { node: this.nodes.get(node.id) ?? node, source });

      // Determine persistence behavior
      const options: UpdateOptions = { skipPersistence };
      const { shouldMarkAsPersisted } = this.determinePersistenceBehavior(source, options);

      if (shouldMarkAsPersisted) {
        this.persistedNodeIds.add(node.id);
      }
    }

    // End batching and send all notifications
    this.isBatchingNotifications = false;

    // Single hierarchy change log for entire batch
    if (hasHierarchyChanges) {
      log.debug(`Batch hierarchy change: ${nodes.length} nodes added`);
    }

    // Notify all subscribers once per node (but all in same microtask)
    for (const [nodeId, { node, source: nodeSource }] of this.batchedNotifications) {
      this.notifySubscribers(nodeId, node, nodeSource);
    }
    this.batchedNotifications.clear();

    // Note: Persistence is NOT batched - each node persists independently via PersistenceCoordinator
    // This is intentional to maintain individual debouncing and conflict detection per node
  }

  /**
   * Delete a node
   *
   * @param nodeId - ID of node to delete
   * @param source - Source of the deletion
   * @param skipPersistence - Skip database persistence (default: false)
   * @param dependencies - Node IDs that must be persisted before deletion (prevents FOREIGN KEY violations)
   * @param onRefused - Called if the backend refuses the delete via the subtree
   *   access gate, AFTER this store restores its own state. Lets a caller that
   *   also removed the node optimistically from its OWN state (e.g. the reactive
   *   view service's `_rootNodeIds`/`_uiState`) restore that too — the store can't
   *   reach those layers. Not called for success or any other error.
   */
  deleteNode(
    nodeId: string,
    source: UpdateSource,
    skipPersistence = false,
    dependencies: string[] = [],
    onRefused?: () => void
  ): void {
    this.removeNode(nodeId, source, skipPersistence, dependencies, onRefused, null);
  }

  /**
   * Delete a node the editor merged into `survivorId` (Backspace at its start), as
   * `deleteNode` does, except that the daemon moves the merged node's comments to the
   * survivor in the same transaction (`deleteMergedNode`).
   */
  deleteMergedNode(
    nodeId: string,
    survivorId: string,
    source: UpdateSource,
    dependencies: string[] = []
  ): void {
    this.removeNode(nodeId, source, false, dependencies, undefined, { survivorId });
  }

  private removeNode(
    nodeId: string,
    source: UpdateSource,
    skipPersistence: boolean,
    dependencies: string[],
    onRefused: (() => void) | undefined,
    merge: { survivorId: string } | null
  ): void {
    // Cancel any active batch before deletion
    this.cancelBatch(nodeId);

    const node = this.nodes.get(nodeId);
    if (node) {
      // Capture what the optimistic removal is about to strip, so a backend refusal
      // (subtree-access-denied) can restore the node exactly as it was.
      const wasPersisted = this.persistedNodeIds.has(nodeId);
      const detached = this.state.detach(nodeId);
      const unsentTyped = this.unsentTypedWrites.get(nodeId);

      this.refresh(nodeId);
      this.persistedNodeIds.delete(nodeId); // Remove from tracking set
      this.unsentTypedWrites.delete(nodeId);
      this.eviction.cancel(nodeId); // Node is gone — nothing left to evict
      this.notifySubscribers(nodeId, node, source);
      this.unsavedPlaceholders.delete(nodeId);

      log.debug(`Node deleted: ${nodeId}`);

      // Phase 2.4: Persist deletion to database
      const persistBehavior = this.determinePersistenceBehavior(source, { skipPersistence });
      if (persistBehavior.shouldPersist) {
        // Filter dependencies to only include nodes with pending persistence operations
        const pendingDeps = dependencies.filter((depId) =>
          PersistenceCoordinator.getInstance().isPending(depId)
        );

        // Set from inside the closure below when a subtree-access-denied
        // refusal has already raised its own specific notification, so the
        // outer handle.promise.catch() can skip piling a second, generic
        // one on top. Can't just re-check `isSubtreeAccessDenied` on the
        // outer catch's error: the closure re-throws `error` (`dbError
        // instanceof Error ? dbError : new Error(String(dbError))`), which
        // for a plain-object CommandError (the real shape errors cross the
        // Tauri/gRPC boundary in — see `isSubtreeAccessDenied`'s own doc
        // comment) is NOT `instanceof Error`, so it gets wrapped in a fresh
        // generic `Error` that has lost the `.code`/`.conflictData` shape
        // entirely by the time it reaches the outer catch.
        let subtreeAccessDeniedAlreadyNotified = false;

        // Capture handle to catch cancellation errors
        const handle = PersistenceCoordinator.getInstance().persist(
          nodeId,
          async () => {
            try {
              // Get current version for optimistic concurrency control
              // Note: node has already been removed from this.nodes, so we use the captured node variable
              const currentVersion = node.version ?? 1;
              if (merge) {
                await backendAdapter.deleteMergedNode(nodeId, currentVersion, merge.survivorId);
              } else {
                await backendAdapter.deleteNode(nodeId, currentVersion);
              }
              // A tree read in flight neither restores the node nor places it.
              stampChange('edge', nodeId);
            } catch (dbError) {
              const error = dbError instanceof Error ? dbError : new Error(String(dbError));

              // Suppress expected errors in in-memory test mode
              if (shouldLogDatabaseErrors()) {
                log.error(`Database deletion failed for node ${nodeId}:`, error);
              }

              // Always track errors in test environment for verification
              this.trackErrorIfTesting(error);

              // A cascade delete refused by the ADR-041 subtree access gate: the node
              // was already removed optimistically, but nothing was deleted on the
              // backend. Restore exactly what the optimistic removal stripped and
              // surface the refusal to the UI. Non-refusal errors keep today's
              // behavior (the removal stands, error re-thrown to the coordinator).
              if (isSubtreeAccessDenied(dbError)) {
                this.state.reattach(nodeId, detached);
                this.refresh(nodeId);
                if (wasPersisted) {
                  this.persistedNodeIds.add(nodeId);
                }
                if (unsentTyped) this.unsentTypedWrites.set(nodeId, unsentTyped);
                this.notifySubscribers(nodeId, node, source);

                // Let the caller restore its own optimistic removal (view layer)
                // before we surface the refusal.
                onRefused?.();

                showSubtreeAccessDenied(dbError.conflictData.inaccessibleCount);
                subtreeAccessDeniedAlreadyNotified = true;
              }

              throw error; // Re-throw to mark operation as failed in coordinator
            }
            // Only a delete that reached the daemon gets here: the catch above re-throws.
            // A listener's own failure is logged and never marks the delete as failed.
            for (const listener of this.deletePersistedListeners) {
              try {
                listener(nodeId);
              } catch (listenerError) {
                log.error(`A delete listener failed for ${nodeId}:`, listenerError);
              }
            }
          },
          {
            mode: 'immediate',
            dependencies: pendingDeps.length > 0 ? pendingDeps : undefined
          }
        );

        // Handle cancellation errors (expected when operations are superseded)
        handle.promise.catch((err) => {
          if (err instanceof OperationCancelledError) {
            // Operation was cancelled by a newer operation - this is expected
            return;
          }
          // A subtree-access-denied refusal already restored the node and
          // surfaced its own specific notification (showSubtreeAccessDenied)
          // inside the persist closure's own catch above, before re-throwing
          // to mark the coordinator operation failed. Same intent as the
          // isVersionConflict check at the other call sites — don't pile a
          // second, generic notification on top of the one already raised
          // for the exact same event — but implemented via the captured
          // flag rather than re-deriving it from `err` (see
          // `subtreeAccessDeniedAlreadyNotified`'s declaration for why
          // re-checking `isSubtreeAccessDenied(err)` here doesn't work).
          if (subtreeAccessDeniedAlreadyNotified) return;
          // Surface genuine deletion failures visibly, INCLUDING a
          // DependencyFailedError — a dependency this deletion was waiting
          // on (a node that had to finish persisting first, to avoid a
          // FOREIGN KEY violation on the delete) failing or being
          // cancelled. In that case this deletion's own backend RPC never
          // even ran, and nothing else is going to retry it, so leaving
          // this silent (the prior behavior — "Real errors are logged by
          // PersistenceCoordinator" was not actually true; nothing
          // surfaced to the user either way) would mean the node stays
          // gone locally while the deletion never actually reaches the
          // server.
          //
          // PlayRuleRejected audit: this closure's only backend call is
          // `backendAdapter.deleteNode` or `deleteMergedNode` (above). A synchronous invariant
          // rule's `reject` action only ever fires from `create_node`'s and
          // `update_node`'s write paths (see `dispatch_invariant_rules_in_tx`/
          // `dispatch_invariant_rules_for_update_in_tx`, the only two
          // callers) — neither delete runs that dispatch, so a
          // PlayRuleRejected error is structurally unreachable here. No
          // branch needed; this generic write-failure fallback (and the
          // SUBTREE_ACCESS_DENIED branch above it) already cover every
          // failure this closure can actually produce.
          conflictNotifications.add({
            nodeId,
            message: CONFLICT_MESSAGE['write-failure'],
            conflictType: 'write-failure'
          });
        });
      }
    }
  }

  /**
   * Send and clear every typed field pending for `nodeId` through its type's
   * typed update, apply the confirmed values, and settle every staged write's
   * callbacks.
   *
   * Called from every persistence closure that writes the node — typed,
   * generic (`updateNode()`) and batch — before its own RPC, and right after
   * each create path. A queued typed write can be replaced by a later write
   * for the node (see `PersistOptions.collapseKey`); flushing first means its
   * fields still reach the server, ahead of (and at the version before) the
   * replacing write.
   *
   * Owns its own failures and never throws: a typed-update error is reported
   * (notification, OCC hydration, the staging callers' `onPersistError`) here,
   * so it can never fail — or be mistaken for a failure of — the unrelated
   * write whose closure happened to flush it. No-op when nothing is pending,
   * and while the node has not been created yet (its fields wait for the
   * create).
   *
   * Returns `'conflict'` when the send hit a version conflict. The conflict is
   * already reported, and the node's local version may not have been
   * refreshed (hydration is skipped while the node is being edited), so a
   * calling write must not send its own update — it would conflict again and
   * raise a second notification.
   */
  private async sendPendingTypedFields(nodeId: string): Promise<'sent' | 'conflict'> {
    // Nothing staged is the common case for a generic or create closure.
    if (!this.persistedNodeIds.has(nodeId)) return 'sent';
    const staged = this.unsentTypedWrites.get(nodeId);
    if (!staged || staged.patches.length === 0) return 'sent';

    // A move (indent/outdent) bumps the version server-side; sending before it
    // lands would conflict on a stale version.
    const moves = this.movesAhead(nodeId);
    if (moves) await moves;

    // Re-read after the wait: patches staged meanwhile go in this same send.
    const pending = this.unsentTypedWrites.get(nodeId);
    this.unsentTypedWrites.delete(nodeId);
    if (!pending || pending.patches.length === 0) return 'sent';
    // The patches also carry `modifiedAt` for readers; the typed update sends the fields.
    // A cleared field is held as `undefined` locally (it reads as unset); on the wire it
    // is an explicit `null`, because JSON drops `undefined` and an absent field means
    // "leave it unchanged" to the handler.
    const payload: Record<string, unknown> = Object.assign(
      {},
      ...pending.patches.map((patch) => {
        const { modifiedAt: _modifiedAt, ...fields } = patch.changes;
        return Object.fromEntries(
          Object.entries(fields).map(([key, value]) => [key, value === undefined ? null : value])
        );
      })
    );
    const base = this.state.getConfirmed(nodeId) ?? this.nodes.get(nodeId);
    if (!base) return 'sent'; // Evicted or deleted — nothing to write for.

    try {
      // The version read at EXECUTION time picks up any resync that occurred while
      // this operation was queued.
      const reply = (await sendTypedUpdate(
        pending.nodeType,
        nodeId,
        base.version ?? 1,
        payload
      )) as unknown as Record<string, unknown> & { version: number };

      // The reply is confirmed state: its version, the fields this send carried, and the
      // read-only fields, which are the backend's alone (a write can change one —
      // switching a play on clears its suspension — and this client's own writes are
      // not echoed back). A patch a later write added stays and shows over the reply,
      // so no write-order bookkeeping is needed.
      if (reply) {
        const confirmedFields: Record<string, unknown> = { version: reply.version };
        for (const field of Object.keys(payload)) confirmedFields[field] = reply[field];
        for (const field of TYPED_CORE_FIELDS[pending.nodeType] ?? []) {
          if (field.readOnly) confirmedFields[field.wire] = reply[field.wire];
        }
        // Built from the node held and the reply's typed fields only, so it does not
        // supersede a local-only preview (the title) of a field the reply left out.
        this.acknowledge(
          nodeId,
          { ...base, ...confirmedFields } as Node,
          pending.patches,
          false
        );
      } else {
        this.acknowledge(nodeId, null, pending.patches, false);
      }
      for (const callbacks of pending.callbacks) callbacks.onPersistSuccess?.();
      return 'sent';
    } catch (dbError) {
      this.handleTypedWriteFailure(nodeId, pending, dbError);
      return isVersionConflict(dbError) ? 'conflict' : 'sent';
    }
  }

  /**
   * The moves of `nodeId` that the write executing for it must follow — see
   * `movesAheadOfWrite()` — or undefined when there are none. Called from
   * inside a write's closure. Synchronous so a write with nothing to wait for
   * doesn't yield before reading the state it sends.
   */
  private movesAhead(nodeId: string): Promise<void> | undefined {
    // Every caller runs inside the node's executing coordinator write, so the
    // sequence is always defined; without one, wait for every flushed move.
    const sequence =
      PersistenceCoordinator.getInstance().executingSequence(nodeId) ?? Number.POSITIVE_INFINITY;
    const moves = movesAheadOfWrite(nodeId, sequence);
    if (moves) log.debug(`Waiting for pending move operation on ${nodeId.substring(0, 8)}`);
    return moves;
  }

  /**
   * Report a failed typed update: OCC hydration or a play-rule message where
   * those apply, otherwise a write-failure notification plus each staging
   * caller's `onPersistError` so it can correct its own field locally (see
   * `updateNode()`'s onPersistError branch). Does NOT force-revert the node:
   * a newer typed write may already have applied its own optimistic value,
   * and reverting would clobber it — mirrors `updateNode()`'s catch.
   */
  private handleTypedWriteFailure(
    nodeId: string,
    pending: PendingTypedWrite,
    dbError: unknown
  ): void {
    const { nodeType, source } = pending;
    const error = dbError instanceof Error ? dbError : new Error(String(dbError));

    // Suppress expected errors in in-memory test mode
    if (shouldLogDatabaseErrors()) {
      log.error(`Typed ${nodeType} update failed for node ${nodeId}:`, error);
    }
    // Always track errors in test environment for verification
    this.trackErrorIfTesting(error);

    // The write failed: its patches go and readers see the confirmed value again.
    this.dropPatches(nodeId, pending.patches);
    const nodeAfterFailure = this.nodes.get(nodeId);
    if (nodeAfterFailure) {
      this.notifySubscribers(nodeId, nodeAfterFailure, source);
    }

    if (isVersionConflict(dbError)) {
      log.warn(
        `OCC conflict for ${nodeType} node ${nodeId}: ` +
          `expected v${dbError.conflictData.expected}, got v${dbError.conflictData.actual}`
      );
      PersistenceCoordinator.getInstance().clearQueued(nodeId);
      const dropped = this.unsentTypedWrites.get(nodeId);
      this.unsentTypedWrites.delete(nodeId);
      if (dropped) {
        this.dropPatches(nodeId, dropped.patches);
        const droppedError = new Error(
          `Typed ${nodeType} update for node ${nodeId} dropped after a version conflict`
        );
        for (const callbacks of dropped.callbacks) callbacks.onPersistError?.(droppedError);
      }

      const currentNode = dbError.conflictData.current_node
        ? normalizeNodeData(dbError.conflictData.current_node)
        : null;
      if (currentNode) {
        // The daemon's current node is confirmed state; the notification below
        // reports the conflict.
        this.applyDaemonNode(currentNode, false);
        this.persistedNodeIds.add(nodeId);
        const applied = this.nodes.get(nodeId);
        if (applied) {
          this.notifySubscribers(nodeId, applied, { type: 'database', reason: 'occ-resync' });
        }
        this.notifyRemoteApplied(currentNode);
      } else {
        this.resyncNodeFromServer(nodeId).catch((resyncError) => {
          log.error(
            `Failed to resync after OCC error for ${nodeType} node ${nodeId}:`,
            resyncError
          );
        });
      }

      conflictNotifications.add({
        nodeId,
        message: CONFLICT_MESSAGE['version-mismatch'],
        conflictType: 'version-mismatch'
      });
    } else if (isPlayRuleRejected(dbError)) {
      // A synchronous invariant rule vetoed the write. Nothing changed
      // server-side, so only the rule's own message needs surfacing.
      log.warn(
        `Play rule rejected update for ${nodeType} node ${nodeId}: ` + dbError.conflictData.message
      );
      conflictNotifications.add({
        nodeId,
        message: dbError.conflictData.message,
        conflictType: 'play-rule-rejected'
      });
    } else {
      for (const callbacks of pending.callbacks) callbacks.onPersistError?.(error);
      // Surface the failure visibly so users know their change didn't save —
      // matches updateNode()'s/deleteNode()'s outer catch.
      conflictNotifications.add({
        nodeId,
        message: CONFLICT_MESSAGE['write-failure'],
        conflictType: 'write-failure'
      });
    }
  }

  /**
   * Update a task node's typed fields (status, priority, dates).
   * See `updateTypedNode()` for the write path.
   */
  updateTaskNode(
    nodeId: string,
    update: import('$lib/types').TaskNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'task', { ...update }, source);
  }

  /**
   * Update an issue's typed fields: a task's, with the issue's statuses, and
   * its pullRequest and commits. See `updateTypedNode()` for the write path.
   */
  updateIssueNode(
    nodeId: string,
    update: import('$lib/types').IssueNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'issue', { ...update }, source);
  }

  /**
   * Update a person node's typed fields (firstName, lastName, email).
   * See `updateTypedNode()` for the write path.
   */
  updatePersonNode(
    nodeId: string,
    update: import('$lib/types').PersonNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'person', { ...update }, source);
  }

  /**
   * Update a project node's typed fields (status, priority, startDate,
   * endDate). See `updateTypedNode()` for the write path.
   */
  updateProjectNode(
    nodeId: string,
    update: import('$lib/types').ProjectNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'project', { ...update }, source);
  }

  /**
   * Update a software project's typed fields: a project's, its repository and
   * its checkoutPath. See `updateTypedNode()` for the write path.
   */
  updateSoftwareProjectNode(
    nodeId: string,
    update: import('$lib/types').SoftwareProjectNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'software-project', { ...update }, source);
  }

  /**
   * Update a collection's typed field (description). See `updateTypedNode()`
   * for the write path.
   */
  updateCollectionNode(
    nodeId: string,
    update: import('$lib/types').CollectionNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'collection', { ...update }, source);
  }

  /**
   * Update a spec's typed fields (objective, boundaries, specStatus). See
   * `updateTypedNode()` for the write path.
   */
  updateSpecNode(
    nodeId: string,
    update: import('$lib/types').SpecNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'spec', { ...update }, source);
  }

  /**
   * Update a decision's typed field (decisionStatus). See `updateTypedNode()`
   * for the write path.
   */
  updateDecisionNode(
    nodeId: string,
    update: import('$lib/types').DecisionNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'decision', { ...update }, source);
  }

  /**
   * Update a skill's typed fields (useFor, notFor, toolWhitelist,
   * maxIterations). See `updateTypedNode()` for the write path.
   */
  updateSkillNode(
    nodeId: string,
    update: import('$lib/types').SkillNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'skill', { ...update }, source);
  }

  /**
   * Update the database-settings node's typed field (requiredExtensions).
   * See `updateTypedNode()` for the write path.
   */
  updateDatabaseSettingsNode(
    nodeId: string,
    update: import('$lib/types').DatabaseSettingsNodeUpdate,
    source: UpdateSource
  ): void {
    this.updateTypedNode(nodeId, 'database-settings', { ...update }, source);
  }

  /**
   * Update a saved query's typed fields (targetType, filters, sorting, limit,
   * generatedBy, generatorContext, viewConfig). See `updateTypedNode()` for
   * the write path.
   */
  updateQueryNode(
    nodeId: string,
    update: import('$lib/types').QueryNodeUpdate,
    source: UpdateSource,
    options: Pick<UpdateOptions, 'onPersistSuccess' | 'onPersistError'> = {}
  ): void {
    this.updateTypedNode(nodeId, 'query', { ...update }, source, options);
  }

  /**
   * Update a play's typed fields (rules, description, enabled). See
   * `updateTypedNode()` for the write path.
   */
  updatePlayNode(
    nodeId: string,
    update: import('$lib/types').PlayNodeUpdate,
    source: UpdateSource,
    options: Pick<UpdateOptions, 'onPersistSuccess' | 'onPersistError'> = {}
  ): void {
    this.updateTypedNode(nodeId, 'play', { ...update }, source, options);
  }

  /**
   * Write a core type's typed fields (`TYPED_CORE_FIELDS`) through its typed
   * backend update (`updateTaskNode` and its siblings on the backend
   * adapter).
   *
   * Core fields have exactly one home on a typed node — the top level — so
   * this is the only write path for them; `properties` carries extension
   * fields and goes through `updateNode()`. Applies the change optimistically
   * and queues it in `unsentTypedWrites`; `sendPendingTypedFields()` sends it.
   *
   * Two guarantees, both field-scoped:
   *
   * - **No lost fields.** A queued typed write can be replaced by a later
   *   write for the node. Staged fields accumulate, and whichever
   *   write for the node runs next — typed, generic or batch — sends them all
   *   first, so a superseded write's fields ride along with its replacement.
   * - **No transient clobber.** See `bumpTypedFieldSeq()`: a response only
   *   applies a field whose write-sequence hasn't moved since it was sent, so
   *   a newer optimistic value is never overwritten by an older confirmation.
   *
   * A node not yet created has no server-side row to update, so its fields
   * are staged without a write of their own — an immediate write here would
   * also cancel the node's pending debounced create. They are sent right after
   * the create lands.
   *
   * `null` clears a field; locally a cleared field reads as `undefined`, the
   * same as the backend's typed shape, which omits unset fields.
   *
   * `options.onPersistSuccess`/`onPersistError` behave as in `updateNode()`:
   * success once the staged fields are confirmed, error for a failure that is
   * neither a version conflict nor a play-rule rejection (both of which
   * resolve the node's state themselves). They travel with the staged fields,
   * so they fire whichever write ends up sending them.
   */
  updateTypedNode(
    nodeId: string,
    nodeType: TypedNodeType,
    update: Record<string, unknown>,
    source: UpdateSource,
    options: Pick<UpdateOptions, 'onPersistSuccess' | 'onPersistError'> = {}
  ): void {
    const existingNode = this.nodes.get(nodeId);
    if (!existingNode) {
      log.warn(`Cannot update non-existent ${nodeType} node: ${nodeId}`);
      return;
    }

    if (existingNode.nodeType !== nodeType) {
      log.warn(`Typed ${nodeType} update called on a ${existingNode.nodeType} node: ${nodeId}`);
      return;
    }

    const allowed = writableTypedCoreKeys(nodeType);
    const fields = Object.keys(update).filter(
      (key) => allowed.includes(key) && update[key] !== undefined
    );
    if (fields.length === 0) {
      log.warn(
        `Typed ${nodeType} update has no typed fields (received: ${Object.keys(update).join(', ') || '(none)'})`
      );
      return;
    }

    const localChanges: Record<string, unknown> = {};
    for (const field of fields) {
      localChanges[field] = update[field] ?? undefined;
    }
    this.unsentTypedWrites.stage(
      nodeId,
      nodeType,
      source,
      this.state.addPatch(nodeId, {
        ...(localChanges as Partial<Node>),
        modifiedAt: new Date().toISOString()
      }),
      { onPersistSuccess: options.onPersistSuccess, onPersistError: options.onPersistError }
    );

    this.refresh(nodeId);
    const updatedNode = this.nodes.get(nodeId)!;
    this.notifySubscribers(nodeId, updatedNode, source);

    // Not created yet: the create path sends the staged fields once it lands.
    if (!this.persistedNodeIds.has(nodeId)) return;

    // A select or a toggle is one discrete edit and is sent at once. A skill's
    // use_for or not_for is typed a keystroke at a time and its save asks for
    // the closest skills, which embeds every skill of its role, so it waits
    // out the debounce like a content edit and is compared once per save.
    const handle = PersistenceCoordinator.getInstance().persist(
      nodeId,
      async () => {
        await this.sendPendingTypedFields(nodeId);
      },
      {
        mode: isExactly(nodeType, 'skill') && changesSkillText(update) ? 'debounce' : 'immediate'
      }
    );
    // Superseded (OperationCancelledError) is expected — the replacing write
    // sends these fields. sendPendingTypedFields itself never rejects, so
    // anything else (e.g. a failed dependency) is unexpected and logged.
    handle.promise.catch((err) => {
      if (err instanceof OperationCancelledError) return;
      log.error(`Typed ${nodeType} write for node ${nodeId} did not run:`, err);
    });
  }

  /**
   * The current database generation (see `databaseEpoch`). A fetch-then-write
   * path captures this before awaiting the daemon; if it has advanced by the
   * time the response lands, the active database was switched underneath the
   * read and the result belongs to the previous database — the caller must drop
   * it rather than write it into the now-active store.
   */
  currentEpoch(): number {
    return this.databaseEpoch;
  }

  /**
   * Evict every cached node and its per-node metadata.
   *
   * Used both by tests and by the ADR-053 database hot-swap: switching the
   * active local database must never leave the previous database's nodes
   * visible. Clearing the reactive `nodes` map plus notifying subscribers makes
   * consumers re-derive against the now-empty store and reload from the
   * newly-active database. Every evicted node is reported — with its last
   * cached value and `STORE_CLEARED_SOURCE` — to its per-node subscribers and
   * to every wildcard subscriber, after all state is cleared. Component
   * subscriptions themselves are preserved.
   *
   * Hot-swap callers must flush pending saves (`flushAllPendingSaves`) BEFORE
   * switching the routed clients so in-flight writes land in the database they
   * were made against, not the one being switched to.
   *
   * Bumps `databaseEpoch` so any read dispatched against the previous database
   * but still in flight is dropped rather than written into the now-active
   * store — see `currentEpoch()`.
   */
  clearAll(): void {
    this.databaseEpoch++;
    skillComparisons.clear();
    const evicted = [...this.nodes.values()];
    this.forgetAll();
    this.unsentTypedWrites.clear();
    this.persistedNodeIds.clear();
    this.unsavedPlaceholders.clear();
    this.batchedNotifications.clear();
    this.activeBatches.clear();
    this.pendingTreeLoads.clear();
    this.appliedTreeReads.clear();
    this.resyncingNodes.clear();
    this.resyncQueued.clear();
    this.eviction.reset();
    this.notifyAllSubscribers(evicted, STORE_CLEARED_SOURCE);
  }

  // ========================================================================
  // New Methods for BaseNodeViewer Migration
  // ========================================================================

  /**
   * Merge a freshly-fetched `mentionedIn` list onto an already-cached node and
   * notify subscribers. No-ops if the node isn't cached (nothing to merge onto).
   *
   * Backlinks are fetched independently of the node payload (see
   * `doLoadChildrenTree`/`refreshMentionedIn`), so every
   * caller that fetches them needs this same "merge onto whatever's cached, keep
   * everything else" step rather than overwriting the whole node.
   */
  private applyMentionedIn(nodeId: string, mentionedIn: NodeReference[]): void {
    const existing = this.nodes.get(nodeId);
    if (!existing) return;
    // Backlinks come from the daemon: confirmed state when the node is confirmed, and
    // otherwise (a node not created yet) a local-only patch.
    const confirmed = this.state.getConfirmed(nodeId);
    if (confirmed) this.applyDaemonNode({ ...confirmed, mentionedIn });
    else {
      this.state.addPatch(nodeId, { mentionedIn }, { localOnly: true });
      this.refresh(nodeId);
    }
    const updated = this.nodes.get(nodeId) ?? { ...existing, mentionedIn };
    this.notifySubscribers(nodeId, updated, { type: 'database', reason: 'mention-refresh' });
  }

  /**
   * Refetch backlinks (mentionedIn) for a single node and merge them into the
   * store. Called by the sync listener when a `mentions` relationship is
   * created/deleted so the panel updates without a reload — see
   * `tauri-sync-listener.ts`'s `mentions` branches.
   *
   * No-ops if the node isn't currently cached: nothing is displaying it, so
   * there's nothing to refresh (and no risk of missing the refresh later —
   * the node's next `loadChildrenTree` call fetches
   * backlinks fresh regardless).
   */
  async refreshMentionedIn(nodeId: string): Promise<void> {
    if (!this.nodes.has(nodeId)) return;
    const mentionedIn = await backendAdapter.getMentioningContainers(nodeId);
    this.applyMentionedIn(nodeId, mentionedIn);
  }

  /**
   * Load entire children tree recursively from database for a parent
   *
   * This method uses getChildrenTree which returns nested NodeWithChildren structure.
   * It recursively flattens all nodes into the store and registers ALL parent-child
   * edges in the structureTree, enabling proper expand/collapse for nested hierarchies.
   *
   * Domain events also populate the structureTree; loading the entire tree
   * upfront registers its edges without waiting for them.
   *
   * @param parentId - The parent node ID to load tree for
   * @returns Array of ALL nodes (flattened) loaded from database
   */
  async loadChildrenTree(parentId: string): Promise<Node[]> {
    // Check if a load is already in progress for this parent
    const existingLoad = this.pendingTreeLoads.get(parentId);
    if (existingLoad) {
      return existingLoad;
    }

    // Create new load promise and track it
    const loadPromise = this.doLoadChildrenTree(parentId);
    this.pendingTreeLoads.set(parentId, loadPromise);

    try {
      const result = await loadPromise;
      return result;
    } finally {
      // Clean up tracking after load completes (success or failure). A catch-up
      // forgets loads in flight, so a later load may hold this slot by now.
      if (this.pendingTreeLoads.get(parentId) === loadPromise) {
        this.pendingTreeLoads.delete(parentId);
      }
    }
  }

  private async doLoadChildrenTree(parentId: string): Promise<Node[]> {
    const ticket = beginRead();
    try {
      // ADR-053: capture the database generation before the daemon read so a
      // switch mid-flight is detectable below.
      const epoch = this.databaseEpoch;

      // Backlinks are a separate resource, fetched in parallel with the tree
      // rather than embedded in the node payload — see mentions-and-references.md.
      const [tree, mentionedIn] = await Promise.all([
        backendAdapter.getChildrenTree(parentId),
        backendAdapter.getMentioningContainers(parentId)
      ]);

      // The active database switched while this read was in flight — the tree
      // belongs to the previous database, so drop it rather than batch it (and
      // its structureTree edges) into the now-active store.
      if (this.databaseEpoch !== epoch) return [];

      // A read of this parent that started later has already been applied:
      // this one was served before it and would undo what it showed.
      if ((this.appliedTreeReads.get(parentId) ?? 0) > ticket.number) return [];
      this.appliedTreeReads.set(parentId, ticket.number);

      if (!tree) {
        // Date nodes are virtual — they are created lazily in the backend when their first
        // child is saved. A brand-new date node that has never been persisted will return an
        // empty tree here. Synthesize a minimal in-memory node so BaseNodeViewer's
        // post-load existence check does not mistake it for a deleted/stale node and close
        // the tab.
        if (isValidDateId(parentId)) {
          const now = new Date().toISOString();
          const virtualDateNode: Node = {
            lifecycleStatus: 'active',
            id: parentId,
            nodeType: 'date',
            content: '',
            version: 0, // 0 = placeholder; real version assigned by backend on first write
            createdAt: now,
            modifiedAt: now,
            properties: {}
          };
          // Use database source so determinePersistenceBehavior marks this as persisted and
          // does not trigger an unwanted write for this virtual placeholder.
          const virtualSource = { type: 'database' as const, reason: 'virtual-date-node' };
          this.setNode(virtualDateNode, virtualSource);
        }
        return [];
      }

      const allNodes: Node[] = [];
      const allRelationships: Array<{ parentId: string; childId: string; order: number }> = [];
      const databaseSource = { type: 'database' as const, reason: 'loaded-from-db' };

      // OPTIMIZATION: Add parent node itself to the store
      // This eliminates the need for a separate getNode() call in base-node-viewer
      // CRITICAL: Only add parent if not already in store to avoid overwriting pending
      // optimistic updates. If the parent was recently modified (e.g., slash command type
      // conversion), batchSetNodes with a database source would overwrite the in-memory
      // version with stale data, causing the subsequent persist to send wrong content.
      // Example: /customer slash command sets content='Untitled', but loadChildrenTree
      // immediately overwrites it with content='/customer' from the database before the
      // 500ms debounce persist fires.
      const { children: _children, ...parentNodeFields } = tree;
      const parentNode: Node = parentNodeFields as Node;
      const cachedParent = this.nodes.get(parentNode.id);
      if (!cachedParent) {
        allNodes.push({ ...parentNode, mentionedIn });
      } else if (
        typeof parentNode.version === 'number' &&
        typeof cachedParent.version === 'number' &&
        parentNode.version > cachedParent.version
      ) {
        // Another writer changed the parent since it was cached (a reopen
        // after missed events re-reads it here). The remote-update policy in
        // batchSetNodes still leaves it alone while the user edits it.
        allNodes.push({ ...parentNode, mentionedIn });
      }

      // Helper to recursively process NodeWithChildren and collect nodes + edges
      // OPTIMIZED: Collects all nodes first, then batch adds them
      const processNode = (child: import('$lib/types').ChildTreeNode, nodeParentId: string) => {
        // Extract Node fields (the nesting and the edge's key are not the node's)
        const { children, siblingOrder, ...nodeFields } = child;
        const node: Node = nodeFields as Node;

        // Collect node (don't add to store yet - batched later)
        allNodes.push(node);

        // Collect parent-child edge (don't add to structureTree yet). The
        // order is the stored key, never the child's position in this read:
        // later events and placements are compared against it.
        allRelationships.push({ parentId: nodeParentId, childId: node.id, order: siblingOrder });

        // Recursively process children
        for (const grandchild of children ?? []) {
          processNode(grandchild, node.id);
        }
      };

      // Process all direct children of the parent
      for (const child of tree.children ?? []) {
        processNode(child, parentId);
      }

      // A change made after this read began, by an event or by this window's
      // own write or move, may be newer than the read: the read leaves each
      // node and edge it touched as that change left it. A node this window
      // is deleting is not restored. Node data is also guarded by version in
      // batchSetNodes.
      const coordinator = PersistenceCoordinator.getInstance();
      const freshNodes = allNodes.filter(
        (node) =>
          !changedSince(ticket, 'node', node.id) &&
          (this.nodes.has(node.id) || !coordinator.hasPending(node.id))
      );

      // OPTIMIZATION: Batch add all nodes at once (single notification cycle)
      if (freshNodes.length > 0) {
        this.batchSetNodes(freshNodes, databaseSource);
      }

      // Backlinks are fetched only here, so they apply whether or not the
      // parent node itself was taken from the read.
      this.applyMentionedIn(parentNode.id, mentionedIn);

      // The read holds the complete child list of the parent and of every node
      // under it, so the tree takes the read's edges and orders under those
      // parents and drops the edges the database no longer has. It leaves a
      // child whose edge changed after the read began or is still being
      // written, and keeps a cached child the daemon has not created yet.
      structureTree.applyTreeRead(
        allRelationships,
        [parentId, ...allNodes.map((node) => node.id)],
        (childId) =>
          changedSince(ticket, 'edge', childId) ||
          hasPendingEdgeWrite(childId) ||
          coordinator.hasPending(childId),
        (childId) => !this.persistedNodeIds.has(childId)
      );

      // Run invariant check after hydration completes (skipped in test environment
      // because the structureTree singleton accumulates state across tests and
      // produces false-positive orphan violations).
      if (this.hierarchyInvariantChecksEnabled) {
        const nodeIdSet = new Set(this.nodes.keys());
        // Allowlist __root__ sentinel plus any date nodes currently in the tree
        // that aren't in this.nodes (e.g. when loading a child of a date node
        // before the date node itself has been added to the store).
        const virtualIds = new Set<string>(['__root__']);
        for (const treeParentId of structureTree.children.keys()) {
          if (isValidDateId(treeParentId)) virtualIds.add(treeParentId);
        }
        // Scoped to the subtree this load wrote: an inconsistency elsewhere
        // in the global tree is not this load's doing and must not fail it.
        structureTree.assertInvariants(nodeIdSet, virtualIds, parentId);
      }

      // Hand back what the store now holds for the read's nodes, not the
      // read's copies: a node changed or deleted during the read stays so.
      return allNodes.flatMap((node) => this.nodes.get(node.id) ?? []);
    } catch (error) {
      // Suppress expected errors in in-memory test mode
      if (shouldLogDatabaseErrors()) {
        log.error(`Failed to load children tree for parent ${parentId}:`, error);
      }

      throw error;
    } finally {
      endRead();
    }
  }

  // ========================================================================
  // Unsaved placeholder instances
  // ========================================================================

  /**
   * Store-only instances that must not reach the backend yet: a new instance of
   * a type whose schema has required fields without a default is rejected by
   * the backend's validator until those fields are filled. Each entry holds the
   * completeness predicate that decides when the first write may happen.
   * `seenOpen` records that an open tab has displayed the node at least once,
   * so closing that tab (and only then) discards it.
   *
   * Reactive so a form can show "still needed" markers and drop them the moment
   * the node is saved.
   */
  private unsavedPlaceholders = new SvelteMap<
    string,
    { isComplete: (_node: Node) => boolean; seenOpen: boolean }
  >();

  /**
   * Add a node to the store without persisting it, and hold it there until
   * `isComplete` accepts it. The first edit that completes the node is written
   * through the store's normal create path (see `applyUnsavedPlaceholderUpdate`),
   * so the store's persisted-id bookkeeping is never bypassed and no duplicate
   * CREATE can follow. An incomplete placeholder that no open tab shows any
   * longer is discarded without touching the backend.
   */
  createUnsavedPlaceholder(node: Node, isComplete: (_node: Node) => boolean): void {
    this.unsavedPlaceholders.set(node.id, { isComplete, seenOpen: false });
    this.setNode(node, { type: 'viewer', viewerId: 'unsaved-placeholder' }, true);
  }

  /** True while `nodeId` is a store-only placeholder that has not been saved yet. */
  isUnsavedPlaceholder(nodeId: string): boolean {
    return this.unsavedPlaceholders.has(nodeId);
  }

  /** Drop an unsaved placeholder from the store. No backend call is made. */
  discardUnsavedPlaceholder(nodeId: string): void {
    if (!this.unsavedPlaceholders.has(nodeId)) return;
    // Delete while still marked as a placeholder so subscribers hearing the
    // removal can tell it never belonged to any result set.
    this.deleteNode(nodeId, { type: 'viewer', viewerId: 'unsaved-placeholder' }, true);
    this.unsavedPlaceholders.delete(nodeId);
  }

  /**
   * Apply an edit to a held placeholder. Local only until the edited node
   * satisfies its completeness predicate; that edit releases the hold and is
   * written as the node's first persisted state through `setNode`, whose
   * viewer-sourced write of an id outside `persistedNodeIds` is the store's
   * CREATE path.
   */
  private applyUnsavedPlaceholderUpdate(
    nodeId: string,
    changes: Partial<Node>,
    source: UpdateSource,
    options: UpdateOptions
  ): void {
    const held = this.unsavedPlaceholders.get(nodeId);
    const existing = this.nodes.get(nodeId);
    if (!held || !existing) {
      this.unsavedPlaceholders.delete(nodeId);
      return;
    }
    const properties = changes.properties
      ? options.replaceProperties
        ? changes.properties
        : mergeProperties(existing.properties, changes.properties)
      : existing.properties;
    const updated: Node = {
      ...existing,
      ...changes,
      ...(changes.properties ? { properties } : {}),
      modifiedAt: new Date().toISOString()
    };

    const localOnly =
      options.skipPersistence || options.persist === false || options.markAsPersistedOnly;
    if (!localOnly && held.isComplete(updated)) {
      this.unsavedPlaceholders.delete(nodeId);
      this.setNode(updated, source);
      // Start the create now rather than after its debounce. The create sends
      // the node as it is when it runs, so a required field emptied again in
      // that window (a character typed, then deleted) would send a node the
      // backend rejects, and nothing would queue another create.
      void this.flushNodeSaves([nodeId]);
      return;
    }

    this.state.addPatch(nodeId, { ...changes, modifiedAt: updated.modifiedAt }, {
      replaceProperties: options.replaceProperties,
      localOnly: true
    });
    this.refresh(nodeId);
    this.notifySubscribers(nodeId, this.nodes.get(nodeId) ?? updated, source);
  }

  /**
   * Check if a node has been persisted to the database
   * @param nodeId - Node ID to check
   * @returns True if node exists in database, false if only in memory
   */
  isNodePersisted(nodeId: string): boolean {
    return this.persistedNodeIds.has(nodeId);
  }

  /**
   * Check if a node has a persistence operation currently executing
   * @param nodeId - Node ID to check
   * @returns True if an operation is in-flight for this node
   */
  isNodePersistenceExecuting(nodeId: string): boolean {
    return PersistenceCoordinator.getInstance().isExecuting(nodeId);
  }

  /**
   * The persistence sequence: every write registered so far has a sequence at
   * or below it. A move records it just before flushing — see `MoveTicket`.
   */
  persistenceSequence(): number {
    return PersistenceCoordinator.getInstance().sequence();
  }

  /**
   * Check if a node has a pending save operation
   * Delegates to PersistenceCoordinator
   *
   * @param nodeId - Node ID to check
   * @returns True if save is pending
   */
  hasPendingSave(nodeId: string): boolean {
    return PersistenceCoordinator.getInstance().isPending(nodeId);
  }

  /**
   * Wait for pending node saves to complete with timeout
   * Delegates to PersistenceCoordinator
   *
   * NOTE: This waits for pending, executing and queued writes, but does NOT
   * start a debounced write early; it settles once the debounce timer fires
   * and the write lands. To start it immediately, use flushNodeSaves().
   *
   * @param nodeIds - Array of node IDs to wait for
   * @param timeoutMs - Timeout in milliseconds (default 5000)
   * @returns Set of node IDs that failed to save
   */
  async waitForNodeSaves(nodeIds: string[], timeoutMs = 5000): Promise<Set<string>> {
    return PersistenceCoordinator.getInstance().waitForPersistence(nodeIds, timeoutMs);
  }

  /**
   * Flush specific pending node saves immediately and wait for completion.
   *
   * Unlike waitForNodeSaves, which waits out a debounced write's timer,
   * this method STARTS debounced operations that haven't started yet.
   *
   * Use this when you need to ensure specific nodes are fully persisted
   * before performing dependent operations (e.g., moveNode that references them).
   *
   * @param nodeIds - Array of node IDs to flush and wait for
   * @param timeoutMs - Timeout in milliseconds (default 5000)
   * @returns Set of node IDs that failed to save
   */
  async flushNodeSaves(nodeIds: string[], timeoutMs = 5000): Promise<Set<string>> {
    return PersistenceCoordinator.getInstance().flushAndWaitForNodes(nodeIds, timeoutMs);
  }

  /**
   * Flush ALL pending saves and wait for completion.
   *
   * This ensures the entire pending operation queue is cleared before proceeding.
   * Use this for structural operations like moveNode that may depend on edges
   * created by any pending save.
   *
   * @param timeoutMs - Timeout in milliseconds (default 5000)
   * @returns Set of node IDs that failed to save
   */
  async flushAllPendingSaves(timeoutMs = 5000): Promise<Set<string>> {
    return PersistenceCoordinator.getInstance().flushAll(timeoutMs);
  }

  /**
   * Get the current count of pending persistence operations.
   * Useful for debugging race conditions.
   */
  getPendingOperationsCount(): number {
    return PersistenceCoordinator.getInstance().getMetrics().pendingOperations;
  }

  // ========================================================================
  // Phase 3: External Update Handling (MCP-Ready)
  // ========================================================================

  /**
   * Handle updates from external sources (MCP server, database sync, etc.)
   *
   * This method provides the integration point for a future MCP server.
   * It routes external updates through the same conflict detection and
   * synchronization pipeline as local edits.
   *
   * @param source - Source type: 'mcp-server', 'database', or 'external'
   * @param update - The node update to apply
   *
   * @example
   * // Future: When the MCP server is ready
   * mcpServer.on('node:updated', (mcpUpdate) => {
   *   sharedStore.handleExternalUpdate('mcp-server', mcpUpdate);
   * });
   *
   * @example
   * // Current: Simulated MCP update for testing
   * const mcpUpdate = {
   *   nodeId: 'test-node',
   *   changes: { content: 'Updated by AI agent' },
   *   source: { type: 'mcp-server' as const, serverId: 'test-server' },
   *   timestamp: Date.now()
   * };
   * sharedStore.handleExternalUpdate('mcp-server', mcpUpdate);
   */
  handleExternalUpdate(
    sourceType: 'mcp-server' | 'database' | 'external',
    update: NodeUpdate
  ): void {
    // Validate the node exists
    if (!this.nodes.has(update.nodeId)) {
      log.warn(`External update for non-existent node: ${update.nodeId} from ${sourceType}`);
      return;
    }

    // Apply the update through standard pipeline
    // This ensures:
    // - Conflict detection happens
    // - All viewers are notified
    // - Metrics are tracked
    // - Events are emitted
    this.updateNode(update.nodeId, update.changes, update.source, {
      // External updates from database should skip persistence to avoid loops
      skipPersistence: sourceType === 'database'
    });
  }

  // ========================================================================
  // Rollback Support (Optimistic Updates)
  // ========================================================================

  /**
   * Resync a node from the server — used after an OCC conflict whose payload did not
   * carry the current node.
   *
   * The fetched node is confirmed state and applies under the version rule, whether or not
   * the node is being edited; a pending patch keeps showing over it until it settles, so
   * the fetch needs no comparison with what was held before it.
   *
   * Safe to call multiple times for the same node: only one fetch runs at a time, but a
   * call that arrives while one is in flight is not dropped — it queues exactly one
   * follow-up, run once the in-flight fetch settles, because that fetch may have been
   * issued before the second failure's state existed.
   */
  async resyncNodeFromServer(nodeId: string): Promise<void> {
    if (this.resyncingNodes.has(nodeId)) {
      log.debug(`Resync already in progress for node ${nodeId}, queuing a follow-up`);
      this.resyncQueued.add(nodeId);
      return;
    }

    this.resyncingNodes.add(nodeId);

    try {
      // A fetch dispatched against the previous database must not land in the
      // now-active store (see `currentEpoch()`).
      const epoch = this.databaseEpoch;
      const serverNode = await backendAdapter.getNode(nodeId);

      if (this.databaseEpoch !== epoch) return;

      if (serverNode) {
        this.persistedNodeIds.add(nodeId);
        if (this.applyDaemonNode(serverNode)) {
          const applied = this.nodes.get(nodeId) ?? serverNode;
          this.notifySubscribers(nodeId, applied, { type: 'database', reason: 'occ-resync' });
          this.notifyRemoteApplied(serverNode);
          log.warn(
            `Node ${nodeId} resynced from server after OCC error ` +
              `(server version: ${serverNode.version ?? 1})`
          );
        }
      } else {
        log.error(`Failed to resync node ${nodeId}: Node not found on server`);
      }
    } catch (error) {
      log.error(`Failed to resync node ${nodeId} from server:`, error);
      throw error;
    } finally {
      this.resyncingNodes.delete(nodeId);
      if (this.resyncQueued.delete(nodeId)) {
        void this.resyncNodeFromServer(nodeId).catch((followUpError) => {
          log.error(`Follow-up resync failed for node ${nodeId}:`, followUpError);
        });
      }
    }
  }

  // ========================================================================
  // Subscription Management (Observer Pattern)
  // ========================================================================

  /**
   * Subscribe to changes for a specific node
   */
  subscribe(nodeId: string, callback: NodeChangeCallback): Unsubscribe {
    const subscription: Subscription = {
      id: `sub_${this.subscriptionIdCounter++}`,
      nodeId,
      callback,
      createdAt: Date.now(),
      callCount: 0
    };

    if (!this.subscriptions.has(nodeId)) {
      this.subscriptions.set(nodeId, new Set());
    }
    this.subscriptions.get(nodeId)!.add(subscription);
    this.metrics.subscriptionCount++;

    // Return unsubscribe function
    return () => {
      const subs = this.subscriptions.get(nodeId);
      if (subs) {
        subs.delete(subscription);
        if (subs.size === 0) {
          this.subscriptions.delete(nodeId);
        }
      }
      this.metrics.subscriptionCount--;
    };
  }

  /**
   * Subscribe to all node changes (wildcard)
   */
  subscribeAll(callback: NodeChangeCallback): Unsubscribe {
    const subscription: Subscription = {
      id: `sub_wildcard_${this.subscriptionIdCounter++}`,
      nodeId: null,
      callback,
      createdAt: Date.now(),
      callCount: 0
    };

    this.wildcardSubscriptions.add(subscription);
    this.metrics.subscriptionCount++;

    return () => {
      this.wildcardSubscriptions.delete(subscription);
      this.metrics.subscriptionCount--;
    };
  }

  /**
   * Report a node the daemon sent and the store took into confirmed state to the listeners
   * registered with `onRemoteNodeApplied` (`remote-node-events.ts`). The edit session is one: it takes the content
   * only while its draft equals its base. The store does not know who listens.
   */
  private notifyRemoteApplied(node: Node): void {
    reportRemoteNodeApplied(node, (listenerError) =>
      log.error(`A remote-node listener failed for ${node.id}:`, listenerError)
    );
  }

  /**
   * Notify subscribers of a node change
   */
  private notifySubscribers(nodeId: string, node: Node, source: UpdateSource): void {
    // Notify node-specific subscribers
    const subs = this.subscriptions.get(nodeId);
    if (subs) {
      for (const sub of subs) {
        try {
          sub.callback(node, source);
          sub.callCount++;
        } catch (error) {
          log.error(`Subscription callback error:`, error);
        }
      }
    }

    // Notify wildcard subscribers
    for (const sub of this.wildcardSubscriptions) {
      try {
        sub.callback(node, source);
        sub.callCount++;
      } catch (error) {
        log.error(`Wildcard subscription callback error:`, error);
      }
    }
  }

  /**
   * Notify node-specific and wildcard subscribers of a wholesale store change
   * (`clearAll()`, `restore()`) — once per affected node, exactly as a normal
   * per-node change would.
   */
  private notifyAllSubscribers(affected: Iterable<Node>, source: UpdateSource): void {
    for (const node of affected) {
      this.notifySubscribers(node.id, node, source);
    }
  }

  /**
   * Determine the type of update based on which fields changed
   *
   * @param changes - Partial node data representing the changes
   * @returns 'structure' for hierarchy changes, 'metadata' for computed fields, 'content' otherwise
   */
  private determineUpdateType(changes: Partial<Node>): 'content' | 'structure' | 'metadata' {
    // Structural changes (hierarchy/ordering) are now handled via backend moveNode()
    // Frontend no longer tracks beforeSiblingId, so we skip structure detection

    // Metadata-only changes (computed fields that don't affect content)
    if (this.isMetadataOnlyUpdate(changes)) {
      return 'metadata';
    }

    return 'content';
  }

  /**
   * Check if an update only modifies metadata (computed fields)
   *
   * @param changes - Partial node data representing the changes
   * @returns true if only computed/derived fields changed
   */
  private isMetadataOnlyUpdate(changes: Partial<Node>): boolean {
    // Currently only mentions are metadata-only (computed from content)
    // Future: Could include other computed fields (tags, backlinks, etc.)
    return 'mentions' in changes && Object.keys(changes).length === 1;
  }

  // ========================================================================
  // Performance Metrics
  // ========================================================================

  /**
   * Get performance metrics
   */
  getMetrics(): StoreMetrics {
    return { ...this.metrics };
  }

  /**
   * Reset metrics (for testing)
   */
  resetMetrics(): void {
    this.metrics = {
      updateCount: 0,
      avgUpdateTime: 0,
      maxUpdateTime: 0,
      subscriptionCount: this.metrics.subscriptionCount, // Keep subscription count
      rollbackCount: 0
    };
  }

  /**
   * Record operation timing
   */
  private recordMetric(duration: number): void {
    // Call this ONLY for a call that incremented `updateCount`, and exactly
    // once per increment. The incremental mean below is valid only when the
    // count already includes the sample being folded in; called without that,
    // the sample displaces the mean instead of extending it (and divides by
    // zero on the very first such call).
    const count = this.metrics.updateCount;
    const currentAvg = this.metrics.avgUpdateTime;
    this.metrics.avgUpdateTime = (currentAvg * (count - 1) + duration) / count;
    this.metrics.maxUpdateTime = Math.max(this.metrics.maxUpdateTime, duration);
  }

  // ========================================================================
  // Version Management
  // ========================================================================

  /**
   * The version the daemon last confirmed for a node, 0 when none is held. Pending edits
   * never change it.
   */
  getVersion(nodeId: string): number {
    return this.state.getConfirmed(nodeId)?.version ?? 0;
  }

  // ========================================================================
  // Atomic Batch Updates
  // ========================================================================

  /**
   * Start an atomic batch update for a node
   * All subsequent updates for this nodeId will be accumulated until commitBatch()
   *
   * Use this for pattern conversions where content + nodeType must persist together:
   * - Quote blocks: content change + nodeType change must be atomic
   * - Code blocks: content change + nodeType change must be atomic
   * - Ordered lists: content change + nodeType change must be atomic
   *
   * @param nodeId - Node to batch updates for
   * @param timeoutMs - Auto-commit timeout in ms (default: DEFAULT_BATCH_TIMEOUT_MS = 2000ms)
   * @returns Batch ID for tracking
   *
   * @example
   * ```typescript
   * const batchId = store.startBatch(nodeId);
   * store.addToBatch(nodeId, { content: '> Quote text' });
   * store.addToBatch(nodeId, { nodeType: 'quote-block' });
   * store.commitBatch(nodeId); // Atomically persists both changes
   * ```
   */
  startBatch(nodeId: string, timeoutMs = DEFAULT_BATCH_TIMEOUT_MS): string {
    // Cancel existing batch if any (ensures clean state)
    this.cancelBatch(nodeId);

    // CRITICAL: Cancel any pending non-batched persistence operations
    // This prevents race between old debounced updates and new batch
    PersistenceCoordinator.getInstance().cancelPending(nodeId);

    // Use counter-based batch ID to prevent timing collisions
    // (Date.now() can return same value for rapid successive calls)
    const batchId = `batch-${nodeId}-${this.batchIdCounter++}`;
    const createdAt = Date.now();

    // Auto-commit after timeout to prevent abandoned batches
    const timeout = setTimeout(() => {
      log.warn(' Auto-committing batch after inactivity timeout', {
        batchId,
        nodeId,
        timeoutMs,
        age: Date.now() - createdAt
      });
      this.commitBatch(nodeId);
    }, timeoutMs);

    this.activeBatches.set(nodeId, {
      nodeId,
      changes: {},
      patches: [],
      batchId,
      createdAt,
      timeout,
      timeoutMs
    });

    return batchId;
  }

  /**
   * Add changes to the active batch for a node
   * Changes are accumulated and merged (later changes override earlier ones)
   * Updates in-memory state immediately (optimistic update)
   *
   * @param nodeId - Node to update
   * @param changes - Partial node changes to add to batch
   *
   * @example
   * ```typescript
   * store.startBatch(nodeId);
   * store.addToBatch(nodeId, { content: '1. ' });         // First change
   * store.addToBatch(nodeId, { nodeType: 'ordered-list' }); // Second change
   * store.commitBatch(nodeId); // Both persist atomically
   * ```
   */
  addToBatch(nodeId: string, changes: Partial<Node>): void {
    const batch = this.activeBatches.get(nodeId);
    if (!batch) {
      log.warn(' Attempted to add to non-existent batch', {
        nodeId,
        changes: Object.keys(changes)
      });
      return;
    }

    // Merge changes into batch (later changes override)
    Object.assign(batch.changes, changes);

    // Update in-memory state immediately (optimistic)
    if (this.nodes.has(nodeId)) {
      batch.patches.push(this.state.addPatch(nodeId, changes));
      this.refresh(nodeId);

      // Notify subscribers of optimistic update
      this.notifySubscribers(nodeId, this.nodes.get(nodeId)!, {
        type: 'viewer',
        viewerId: 'batch'
      });
    }

    // Reset timeout to extend batch lifetime while user is actively making changes
    // This ensures batch only commits after true inactivity (no changes for N seconds)
    this.resetBatchTimeout(nodeId);
  }

  /**
   * Commit an active batch atomically
   * Runs placeholder detection on final state and persists if not a placeholder
   *
   * Edge case handling:
   * - If node was previously persisted and becomes a placeholder (user deleted content),
   *   still persist to update database with empty/placeholder state
   *
   * @param nodeId - Node whose batch to commit
   */
  commitBatch(nodeId: string): void {
    const batch = this.activeBatches.get(nodeId);
    if (!batch) {
      return; // No batch active, nothing to commit
    }

    // CRITICAL: Clear timeout and remove batch FIRST (ensures cleanup even on error)
    // This prevents memory leaks if persistBatchedChanges() throws
    clearTimeout(batch.timeout);
    this.activeBatches.delete(nodeId);

    try {
      // Get final node state after all batch changes
      const finalNode = this.nodes.get(nodeId);
      if (!finalNode) {
        log.warn(' Batch commit aborted - node not found', {
          nodeId,
          batchId: batch.batchId
        });
        return;
      }

      // Nothing to persist if batch has no changes
      if (Object.keys(batch.changes).length === 0) {
        return;
      }

      // Always persist batched changes - even blank/syntax-only nodes
      // Real nodes (created by user actions) should always be persisted
      // The viewer-local placeholder never enters batch system
      this.persistBatchedChanges(nodeId, batch.changes, finalNode, batch.patches);
    } catch (error) {
      log.error(' Batch commit error', {
        nodeId,
        batchId: batch.batchId,
        error
      });
      // Re-throw to surface to caller, but cleanup is already done
      throw error;
    }
  }

  /**
   * Cancel an active batch without persisting
   * Used when batch should be abandoned (e.g., node deleted during batch)
   *
   * @param nodeId - Node whose batch to cancel
   */
  cancelBatch(nodeId: string): void {
    const batch = this.activeBatches.get(nodeId);
    if (batch) {
      clearTimeout(batch.timeout);
      this.activeBatches.delete(nodeId);
      // An abandoned batch's changes were never written: its patches go.
      if (batch.patches.length > 0) this.dropPatches(nodeId, batch.patches);
    }
  }

  /**
   * Commit all active batches globally
   * Used when component unmounts to ensure all pending batched changes are saved
   */
  commitAllBatches(): void {
    const nodeIds = Array.from(this.activeBatches.keys());
    log.debug(`Committing all batches: ${nodeIds.length} active`);
    for (const nodeId of nodeIds) {
      this.commitBatch(nodeId);
    }
  }

  /**
   * Reset the auto-commit timeout for an active batch
   * Extends the batch lifetime when user continues making changes
   *
   * This implements "true inactivity" timeout:
   * - Timer resets on every change (content, nodeType, metadata, etc.)
   * - Batch only commits after N seconds of NO activity
   * - Prevents premature commits while user is actively typing
   *
   * @param nodeId - Node whose batch timeout to reset
   *
   * @example
   * ```typescript
   * store.startBatch(nodeId); // Start with default timeout (2s)
   * // ... user types ...
   * store.addToBatch(nodeId, { content: 'new' }); // Resets timeout to 2s
   * // ... user types more ...
   * store.addToBatch(nodeId, { content: 'newer' }); // Resets timeout to 2s again
   * // ... after 2s of no activity, auto-commit fires
   * ```
   */
  private resetBatchTimeout(nodeId: string): void {
    const batch = this.activeBatches.get(nodeId);
    if (!batch) {
      return; // No batch active
    }

    // Clear existing timeout
    clearTimeout(batch.timeout);

    // Create new timeout with same duration
    const timeout = setTimeout(() => {
      this.commitBatch(nodeId);
    }, batch.timeoutMs);

    // Update batch with new timeout (keep other properties)
    batch.timeout = timeout;
  }

  /**
   * Persist batched changes atomically
   * Delegates to existing persistence infrastructure
   *
   * @param nodeId - Node to persist
   * @param changes - Accumulated changes from batch
   * @param finalNode - Final node state after batch
   */
  private persistBatchedChanges(
    nodeId: string,
    changes: Partial<Node>,
    finalNode: Node,
    patches: Patch[]
  ): void {
    const isPersistedToDatabase = this.persistedNodeIds.has(nodeId);

    // Use PersistenceCoordinator for coordinated persistence
    // Sibling ordering is now managed via fractional position IDs in the backend
    // No frontend foreign key dependency tracking needed for beforeSiblingId
    const dependencies: Array<string | (() => Promise<void>)> = [];

    // Persist with immediate mode (batches should not be debounced)
    const handle = PersistenceCoordinator.getInstance().persist(
      nodeId,
      async () => {
        try {
          // RACE CONDITION HANDLING:
          // ========================
          // SCENARIO: User types "> text" in text node
          // t=0ms:    Content "> " queued for debounced persistence (500ms delay)
          // t=200ms:  Pattern detected → startBatch() called
          // t=300ms:  User continues typing → batched updates accumulate
          // t=500ms:  Debounced persistence fires → node persisted via old path (race!)
          // t=2200ms: Batch commits → tries CREATE but node already exists
          //
          // SOLUTION: Try CREATE first (standard case), but if it fails with UNIQUE constraint,
          // fall back to UPDATE with batched changes to fix the race
          //
          // STRATEGY: Try UPDATE first if we know node is persisted, otherwise CREATE
          if (isPersistedToDatabase) {
            // Typed fields a superseded typed write left pending go first —
            // see `sendPendingTypedFields()`. A conflict there has already
            // been reported and leaves this write's version stale too.
            if ((await this.sendPendingTypedFields(nodeId)) === 'conflict') {
              log.warn(
                `Batched update for node ${nodeId} skipped after a version conflict ` +
                  `(dropped: ${Object.keys(changes).join(', ')})`
              );
              return;
            }

            // CRITICAL: Wait for any move this UPDATE must follow.
            // Move operations (indent/outdent) increment the version in the backend.
            // If we UPDATE before the move completes, we'll have a version mismatch.
            let currentNode = this.nodes.get(nodeId);
            const movesAhead = this.movesAhead(nodeId);
            if (movesAhead) {
              await movesAhead;
              // Re-read current node to get updated version after move
              const refreshedNode = this.nodes.get(nodeId);
              if (refreshedNode) {
                currentNode = refreshedNode;
              }
            }

            // Get current version for optimistic concurrency control
            const currentVersion = currentNode?.version ?? finalNode.version ?? 1;

            // CRITICAL: Capture updated node to get new version from backend
            // This prevents version conflicts on subsequent updates
            const updatedNodeFromBackend = await backendAdapter.updateNode(
              nodeId,
              currentVersion,
              changes
            );

            // Update local node with backend version
            this.acknowledge(nodeId, updatedNodeFromBackend, patches);
          } else {
            // Try CREATE, but handle race condition where old path persisted first
            try {
              const batchCreateInput: import('$lib/services/backend-adapter').CreateNodeInput = {
                id: finalNode.id,
                nodeType: finalNode.nodeType,
                content: finalNode.content,
                properties: finalNode.properties,
                mentions: finalNode.mentions,
                parentId: this.getParentId(nodeId),
                insertPosition: null
              };
              // The create sends the node as it is now: every patch held now.
              const createCovered = this.createCoveredPatches(nodeId);
              await this.persistCreate(batchCreateInput);
              this.persistedNodeIds.add(nodeId);

              // CRITICAL: Fetch the created node to get its version from backend
              // This prevents version conflicts on subsequent updates
              const createdNode = await backendAdapter.getNode(nodeId);
              this.acknowledge(nodeId, createdNode, createCovered);
            } catch (createError) {
              // If CREATE fails (node already exists from race), try UPDATE with batched changes
              if (
                createError instanceof Error &&
                (createError.message.includes('UNIQUE constraint') ||
                  createError.message.includes('already exists'))
              ) {
                // Race detected: Old debounced path persisted before batch started
                // Update with batched changes to fix inconsistent state
                // First wait for any move this UPDATE must follow
                let raceCurrentNode = this.nodes.get(nodeId);
                const movesAhead = this.movesAhead(nodeId);
                if (movesAhead) {
                  await movesAhead;
                  const refreshed = this.nodes.get(nodeId);
                  if (refreshed) {
                    raceCurrentNode = refreshed;
                  }
                }
                const currentVersion = raceCurrentNode?.version ?? finalNode.version ?? 1;
                const updatedNodeFromBackend = await backendAdapter.updateNode(
                  nodeId,
                  currentVersion,
                  changes
                );
                this.persistedNodeIds.add(nodeId);

                // Update local node with backend version
                this.acknowledge(nodeId, updatedNodeFromBackend, patches);
              } else {
                throw createError;
              }
            }
          }
          // Typed fields staged while the node awaited its create go out now — see `sendPendingTypedFields()`.
          await this.sendPendingTypedFields(nodeId);
        } catch (dbError) {
          const error = dbError instanceof Error ? dbError : new Error(String(dbError));

          // Suppress expected errors in in-memory test mode
          if (shouldLogDatabaseErrors()) {
            log.error(`Batch persistence failed for node ${nodeId}:`, error);
          }

          // Always track errors in test environment for verification
          this.trackErrorIfTesting(error);

          // A node the daemon confirmed goes back to its confirmed value.
          if (this.state.getConfirmed(nodeId)) this.dropPatches(nodeId, patches);

          throw error;
        }
      },
      {
        mode: 'immediate', // Batches are already accumulated, persist immediately
        dependencies: dependencies.length > 0 ? dependencies : undefined,
        // Sends the `changes` captured at commit, which no later write
        // re-sends — so nothing may replace it (see `PersistOptions.collapseKey`).
        collapseKey: `batch:${++this.uniqueWriteKeyCounter}`
      }
    );

    // Handle cancellation errors (expected when operations are superseded) —
    // matches the other persist() call sites. Without this, a superseded
    // batch write's rejection (e.g. via cancelPending() when a re-batch
    // supersedes an in-flight batch operation) becomes an unhandled promise
    // rejection instead of being tolerated like elsewhere in this file.
    //
    // Unlike updateNode()/updateTaskNodeStatus(), the operation closure above
    // has no OCC-specific handling (no rollback, no resync, no notification)
    // — it only logs and re-throws. So a VERSION_CONFLICT here must NOT be
    // silently swallowed the way it is at those other call sites (where it's
    // already been handled internally): every non-cancellation failure,
    // including OCC, falls through to the write-failure notification below.
    //
    // PlayRuleRejected audit: the closure above calls both
    // `backendAdapter.updateNode` and `backendAdapter.createNode`, so a
    // PlayRuleRejected error is structurally reachable here — same as OCC,
    // and deliberately given the same generic treatment for the same reason:
    // its own `catch (dbError)` re-wraps whatever it re-throws via
    // `dbError instanceof Error ? dbError : new Error(String(dbError))`
    // before it gets here, stripping `.code`/`.conflictData`, so there is
    // nothing left to branch on without restructuring this closure's catch
    // the way `updateNode()`'s/`updateTypedNode()`'s already are — a
    // PlayRuleRejected failure through this path still surfaces visibly,
    // just with the generic write-failure text rather than the rule's own
    // message.
    handle.promise.catch((err) => {
      if (err instanceof OperationCancelledError) {
        // Operation was cancelled by a newer operation - this is expected
        return;
      }
      // Surface write failures visibly so users know their change didn't save
      conflictNotifications.add({
        nodeId,
        message: CONFLICT_MESSAGE['write-failure'],
        conflictType: 'write-failure'
      });
    });
  }

  // ========================================================================
  // Snapshot/Restore for Optimistic Rollback
  // ========================================================================

  /**
   * Check if there are pending database writes
   * Used by tests to wait for all writes to complete
   * Delegates to PersistenceCoordinator
   */
  hasPendingWrites(): boolean {
    const metrics = PersistenceCoordinator.getInstance().getMetrics();
    return metrics.pendingOperations > 0;
  }

  /**
   * Flush all pending persistence operations immediately.
   * Used on window close to prevent data loss.
   *
   * This will:
   * 1. Commit any active batches
   * 2. Execute all debounced persistence operations immediately
   *
   * @returns Promise that resolves when all pending operations complete
   */
  async flushAllPending(): Promise<void> {
    // First, commit all active batches
    this.commitAllBatches();

    // Then flush all pending persistence operations
    await PersistenceCoordinator.getInstance().flushPending();
  }

  /**
   * Get test errors (only populated in test environment)
   * Used by tests to verify database operations succeeded
   */
  getTestErrors(): Error[] {
    return [...this.testErrors];
  }

  /**
   * Track error in test environment for verification
   * Only adds errors when NODE_ENV='test'
   *
   * @param error - Error to track for test verification
   * @private
   */
  private trackErrorIfTesting(error: Error): void {
    if (isTestEnvironment()) {
      this.testErrors.push(error);
    }
  }

  /**
   * Clear test errors
   * Should be called at the start of each test for isolation
   */
  clearTestErrors(): void {
    this.testErrors = [];
  }

  /**
   * Reset store state (for testing only)
   * @internal
   */
  __resetForTesting(): void {
    this.forgetAll();
    this.unsentTypedWrites.clear();
    this.persistedNodeIds.clear();
    this.unsavedPlaceholders.clear();
    this.subscriptions.clear();
    this.wildcardSubscriptions.clear();
    this.reconnectGeneration = 0;
    this.testErrors = [];

    // Cancel all active batches
    for (const [nodeId] of this.activeBatches) {
      this.cancelBatch(nodeId);
    }
    this.activeBatches.clear();

    this.eviction.reset();
    this.eviction.resetInactivityMs();

    this.metrics = {
      updateCount: 0,
      avgUpdateTime: 0,
      maxUpdateTime: 0,
      subscriptionCount: 0,
      rollbackCount: 0
    };
  }
}

// ============================================================================
// Singleton Export
// ============================================================================

/**
 * Singleton instance for application-wide use
 */
export const sharedNodeStore = SharedNodeStore.getInstance();

// A daemon reconnect (crash/restart, or a wedged-channel recovery — see
// daemon-status.ts) means the WatchNodes bridge opened a fresh stream with no
// catch-up replay: any node updates that happened during the outage never
// reached the store. Mark the whole cache possibly-stale so the next time
// each node is hydrated (mount, or navigating back to it), it is re-confirmed
// against the backend instead of trusting a cache entry that predates the
// gap. Mirrors the same reload-on-reconnect idiom `schemasStore` and
// `collectionsData` already use, but lazily per-node instead of eagerly
// reloading everything.
onDaemonReconnect(() => sharedNodeStore.markPossiblyStaleAfterReconnect());

/**
 * Default export
 */
export default SharedNodeStore;
