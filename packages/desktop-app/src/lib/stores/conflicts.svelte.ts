import { invoke } from '@tauri-apps/api/core';
import { createLogger } from '$lib/utils/logger';
import { backendAdapter } from '$lib/services/backend-adapter';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { scheduleCollectionRefresh } from '$lib/utils/collection-refresh';
import { catchUpAfterMissedEvents } from '$lib/services/missed-events-catch-up';

const log = createLogger('Conflicts');

export type ConflictKind = 'unique_field_collision' | 'collection_name_collision';

export type ConflictStatus = 'open' | 'resolved' | 'dismissed';

/** One conflict-journal record (ADR-068). `detail`/`resolution` are already
 * parsed JSON objects by the time they reach the frontend — see
 * `commands::conflicts::proto_to_conflict_record` on the Tauri side. */
export interface ConflictRecord {
  id: string;
  kind: ConflictKind;
  nodeIds: string[];
  detail: Record<string, unknown>;
  status: ConflictStatus;
  detectedAt: string;
  detectedBy: string | null;
  occurrences: number;
  lastSeenAt: string;
  resolvedAt: string | null;
  resolution: Record<string, unknown> | null;
}

/** One entry of the JSON-encoded `Resolution` shape the backend expects. */
export type Resolution =
  | { action: 'dismiss' }
  | { action: 'adopt_existing'; adopted: string }
  | { action: 'rename'; renamed: string; from: string; to: string }
  | { action: 'restore'; restored_to: string }
  | {
      action: 'merge';
      survivor: string;
      loser: string;
      superseded: Record<string, unknown>;
      edges_repointed: number;
      edges_dropped: number;
    };

/**
 * The Conflicts store (ADR-068, conflict-journal-and-resolution.md §6.4):
 * `records` + a `hasOpenFor` derived lookup for the inline per-node
 * indicator, plus the resolution actions. Follows the canonical rune
 * pattern (ADR-049): `$state` fields directly on a plain class, a `$derived`
 * used only to memoize a lookup, methods that read state directly — no
 * `$effect`.
 */
class ConflictsStore {
  records = $state<ConflictRecord[]>([]);
  loaded = $state(false);

  /**
   * Bumped by `invalidateForDatabaseSwitch()`. `load`/`loadForNode` capture
   * this before awaiting and drop their result if it changed, so a read
   * issued against the previous database cannot write that database's
   * journal into a store that now represents a different one (mirrors the
   * `#generation` guard in `schemasStore` / `aiChatsData`).
   */
  #generation = 0;

  private openNodeIds = $derived(
    new Set(
      this.records.filter((r) => r.status === 'open').flatMap((r) => r.nodeIds)
    )
  );

  /** Does `nodeId` participate in at least one OPEN conflict? Drives the
   * inline indicator — a derived read of the journal, never a stored
   * property (conflict-journal-and-resolution.md §6.3). */
  hasOpenFor(nodeId: string): boolean {
    return this.openNodeIds.has(nodeId);
  }

  /**
   * Load every conflict record (used by the Conflicts view). Resolves `true`
   * when the result was applied, `false` when a database switch landed while
   * it was in flight and the result was discarded.
   */
  async load(): Promise<boolean> {
    const generation = this.#generation;
    let records: ConflictRecord[];
    try {
      records =
        (await invoke<ConflictRecord[]>('list_conflicts', {
          input: { status: null, kind: null, limit: null }
        })) ?? [];
    } catch (e) {
      log.warn('Failed to load conflicts', { error: e });
      records = [];
    }
    if (generation !== this.#generation) {
      log.debug('Discarding conflicts load that resolved after a database switch');
      return false;
    }
    this.records = records;
    this.loaded = true;
    return true;
  }

  /**
   * Forget the previous database's journal and invalidate any load still in
   * flight against it. Call before reloading for a newly-active database.
   * Clears `records` immediately rather than waiting on the reload: node ids
   * can repeat across databases (date nodes are keyed by date), so stale
   * records would otherwise flag the new database's nodes as conflicted.
   */
  invalidateForDatabaseSwitch(): void {
    this.#generation++;
    this.records = [];
    this.loaded = false;
  }

  /** Load only the records naming `nodeId` — used by the inline indicator so
   * it doesn't have to wait on (or trigger) a full-list load. */
  async loadForNode(nodeId: string): Promise<ConflictRecord[]> {
    const generation = this.#generation;
    try {
      const records = await invoke<ConflictRecord[]>('conflicts_for_node', { nodeId });
      if (generation !== this.#generation) return [];
      // Merge into the shared cache by id so the full Conflicts view (if open
      // in another pane) and this per-node lookup never disagree.
      const byId = new Map(this.records.map((r) => [r.id, r]));
      for (const r of records ?? []) byId.set(r.id, r);
      this.records = Array.from(byId.values());
      return records ?? [];
    } catch (e) {
      log.warn('Failed to load conflicts for node', { error: e, nodeId });
      return [];
    }
  }

  private async resolve(conflictId: string, resolution: Resolution): Promise<void> {
    // Conflict ids are deterministic (derived from kind + node ids), so the
    // same id can exist in another database — don't patch the new database's
    // copy with the previous one's resolved record.
    const generation = this.#generation;
    try {
      const updated = await invoke<ConflictRecord>('resolve_conflict', {
        conflictId,
        resolution
      });
      if (generation !== this.#generation) return;
      this.records = this.records.map((r) => (r.id === conflictId ? updated : r));
    } catch (e) {
      log.warn('Failed to resolve conflict', { error: e, conflictId, resolution });
      throw e;
    }
  }

  /** Dismiss a conflict record — persisted; re-detection will not re-raise it. */
  async dismiss(conflictId: string): Promise<void> {
    await this.resolve(conflictId, { action: 'dismiss' });
  }

  /** Non-destructive: record that the existing node was adopted instead of a
   * newly-created duplicate. */
  async adoptExisting(conflictId: string, adopted: string): Promise<void> {
    await this.resolve(conflictId, { action: 'adopt_existing', adopted });
  }

  /**
   * Collection-name collisions only: rename one participant so its name no
   * longer collides, then record the rename as this record's resolution.
   * The rename itself is an ordinary `update_node` (not a special backend
   * path) — re-detection finds no collision afterward and the record would
   * close naturally even without this call, but recording the resolution
   * here makes the "why" visible in the Conflicts view immediately rather
   * than waiting for the next reconciliation sweep.
   *
   * `update_node` is one of the writes whose echo the daemon suppresses for
   * this window (the store usually applies it optimistically), so this
   * caller applies the result itself: the store gets the new content and
   * version, and the collections sidebar reloads the new name.
   */
  async rename(conflictId: string, renamed: string, from: string, to: string): Promise<void> {
    const node = await backendAdapter.getNode(renamed);
    if (!node) {
      throw new Error(`Cannot rename: node ${renamed} no longer exists`);
    }
    const updated = await backendAdapter.updateNode(renamed, node.version, { content: to });
    sharedNodeStore.setNode(updated, { type: 'database', reason: 'conflict-rename' }, true);
    scheduleCollectionRefresh();
    await this.resolve(conflictId, { action: 'rename', renamed, from, to });
  }

  /**
   * Where merging `loserId` into `survivorId` would leave the survivor in
   * the tree, without merging. Read-only. Rejects with the same
   * TREE_INVARIANT_VIOLATION (`isTreeInvariantViolation`) the merge itself
   * would, so the view can explain a refusal before the user confirms.
   */
  async previewMerge(survivorId: string, loserId: string): Promise<MergePreview> {
    return invoke<MergePreview>('preview_merge', { survivorId, loserId });
  }

  /**
   * Merge `loserId` into `survivorId` (ADR-068 §5.2) — property union, edge
   * re-pointing, the loser archived. **User-initiated only**: call this
   * exclusively from an explicit user action in the Conflicts view, never
   * automatically at any confidence level (a shared value is evidence, not
   * proof — an auto-merge on a false positive would silently destroy a
   * distinct node's data and re-point its edges onto the wrong survivor).
   *
   * If `conflictId` is given, the record is closed as `resolved` with a
   * `Resolution::Merge` server-side in the same transaction; this refreshes
   * that record locally afterward so the UI reflects it without a full reload.
   * Every open page and sidebar list re-reads after the merge, since this
   * window gets no events for it.
   */
  async merge(
    survivorId: string,
    loserId: string,
    conflictId?: string
  ): Promise<MergeOutcome> {
    // Captured before the merge: a refresh issued after a database switch
    // would read the survivor's records from the newly-active database.
    const generation = this.#generation;
    const outcome = await invoke<MergeOutcome>('merge_nodes', {
      survivorId,
      loserId,
      conflictId: conflictId ?? null
    });
    if (generation !== this.#generation) return outcome;
    // The daemon sends no window the events of its own writes, and a merge
    // rewrites nodes and edges this window may show without placing any of
    // them itself: re-read what is open, as after missed events.
    catchUpAfterMissedEvents();
    if (conflictId) {
      await this.loadForNode(survivorId);
    }
    return outcome;
  }
}

export interface MergeOutcome {
  survivorId: string;
  loserId: string;
  propertiesMerged: number;
  edgesRepointed: number;
  edgesDropped: number;
}

/** Where a merge leaves the survivor — see `previewMerge`. Parents ignore an
 * edge between the two nodes themselves; `null` means a top-level node. */
export interface MergePreview {
  survivorParentId: string | null;
  /** When this differs from `resultingParentId`, the loser's place in the
   * outline is dropped by the merge. */
  loserParentId: string | null;
  /** The survivor's parent after the merge. */
  resultingParentId: string | null;
}

export const conflictsStore = new ConflictsStore();
