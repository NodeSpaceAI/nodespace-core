/**
 * Comments Store
 *
 * Holds the comments a viewer shows: every comment under the root node the viewer
 * is open on, read with one call (`getRootComments`), and the state of each
 * viewer's Comments panel. Components read both directly; nothing here is copied
 * into a component.
 *
 * A comment is never part of the node tree, so it does not live in the shared node
 * store. The store is refreshed after each of this window's own comment writes
 * (the daemon does not echo a window's own writes back) and when a comment event
 * from another client arrives (`noteCommentEvent`).
 *
 * For each node with range comments it also holds the node's displayed text and where
 * each highlight falls in it (`getHighlights`), which the node draws on its rendered
 * text. They are read with the root's comments, and again when the node's text changes
 * (`noteNodeChanged`). Reading them writes nothing.
 */

import { SvelteMap } from 'svelte/reactivity';
import { backendAdapter } from '$lib/services/backend-adapter';
import { onDaemonReconnect } from '$lib/services/daemon-status';
import { isA } from '$lib/types/core-node-types';
import type { CommentRange, CommentThread, NodeHighlights } from '$lib/types';
import { createLogger } from '$lib/utils/logger';

const log = createLogger('CommentsStore');

/** What one root node's comments are known to be. */
export type RootCommentsState =
  | { status: 'loading' }
  | { status: 'ready'; threads: CommentThread[] }
  /** The daemon could not be reached: shown as unavailable, never as none. */
  | { status: 'unavailable' };

/** An open Comments panel. A closed panel has no entry. */
export interface CommentsPanelState {
  /** The node new comments go on, and whose comments the bracket joins. */
  targetId: string;
  /** The comment marked as open, as after following a link to it. */
  activeCommentId: string | null;
  /**
   * Scroll the panel so the node's comments line up with the node, as when the node's
   * count is clicked. Clicking a comment in the panel moves the bracket without it.
   */
  align: boolean;
  /** Text selected on the node to comment on: the new comment covers it. */
  selection: CommentRange | null;
}

/** Wait this long after a comment event before reading, so a burst reads once. */
const REFRESH_DELAY_MS = 50;

const PANEL_KEY_SEPARATOR = '\u0000';

function panelKey(paneId: string, rootId: string): string {
  return `${paneId}${PANEL_KEY_SEPARATOR}${rootId}`;
}

/** Record that `id` was read under `rootId`. */
function remember(map: Map<string, Set<string>>, id: string, rootId: string): void {
  const roots = map.get(id);
  if (roots) roots.add(rootId);
  else map.set(id, new Set([rootId]));
}

/** The number of comments and replies in a list of threads. */
export function countThreads(threads: readonly CommentThread[]): number {
  return threads.reduce((sum, thread) => sum + 1 + thread.replies.length, 0);
}

export class CommentsStore {
  /** Each loaded root's comments, keyed by the root node's id. */
  private readonly roots = new SvelteMap<string, RootCommentsState>();
  /** Each open panel, keyed by pane and root. */
  private readonly panels = new SvelteMap<string, CommentsPanelState>();
  /** How many viewers show each root, so a root nobody shows is dropped. */
  private readonly viewerCounts = new Map<string, number>();
  /**
   * The ids of every comment and reply loaded, with each root they were read under. One
   * node can be under two open roots (a page and, in another pane, a node of it opened
   * as its own page), so an id has a set of roots.
   */
  private readonly knownIds = new Map<string, Set<string>>();
  /** The nodes the loaded comments are on, with each root they were read under. */
  private readonly knownTargets = new Map<string, Set<string>>();
  /** The nodes with range comments, with each root they were read under. */
  private readonly rangeTargets = new Map<string, Set<string>>();
  /** Each node with range comments: its displayed text and where its highlights fall. */
  private readonly highlights = new SvelteMap<string, NodeHighlights>();
  /** The latest highlights read started for each node, as `latestRead` is for roots. */
  private readonly latestHighlightsRead = new Map<string, number>();
  /**
   * The latest read started for each root. Read numbers come from one counter for the
   * whole store and are never reused, so a read still in flight from an earlier viewer
   * of a root can never pass for the latest after the root is shown again.
   */
  private readonly latestRead = new Map<string, number>();
  private readCounter = 0;
  private refreshTimer: ReturnType<typeof setTimeout> | null = null;
  private readonly pendingRefresh = new Set<string>();

  /** A root's comments, or undefined when no viewer has asked for them. */
  get(rootId: string): RootCommentsState | undefined {
    return this.roots.get(rootId);
  }

  /** The threads on one node under a root, oldest first. Empty while loading. */
  threadsOn(rootId: string, targetId: string): CommentThread[] {
    const state = this.roots.get(rootId);
    if (state?.status !== 'ready') return [];
    return state.threads.filter((thread) => thread.targetId === targetId);
  }

  /** How many comments and replies one node under a root has. */
  countOn(rootId: string, targetId: string): number {
    return countThreads(this.threadsOn(rootId, targetId));
  }

  /** A shown node's displayed text and highlights; undefined when it has no range comments. */
  highlightsOn(nodeId: string): NodeHighlights | undefined {
    return this.highlights.get(nodeId);
  }

  /**
   * A node's displayed text as the daemon works it out now, read for a selection on the
   * node; null when its type takes whole-node comments only.
   */
  async displayedText(nodeId: string): Promise<string | null> {
    return (await backendAdapter.getHighlights(nodeId)).displayedText;
  }

  /** A viewer opened on a root: read its comments, once for every viewer showing it. */
  attach(rootId: string): () => void {
    this.viewerCounts.set(rootId, (this.viewerCounts.get(rootId) ?? 0) + 1);
    if (!this.roots.has(rootId)) {
      this.roots.set(rootId, { status: 'loading' });
      void this.refresh(rootId);
    }
    return () => {
      const remaining = (this.viewerCounts.get(rootId) ?? 1) - 1;
      if (remaining > 0) {
        this.viewerCounts.set(rootId, remaining);
        return;
      }
      this.viewerCounts.delete(rootId);
      this.roots.delete(rootId);
      this.latestRead.delete(rootId);
      this.forget(rootId);
      this.dropUnshownHighlights();
      // The root is no longer shown in any pane, so neither is its panel.
      for (const key of [...this.panels.keys()]) {
        if (key.endsWith(`${PANEL_KEY_SEPARATOR}${rootId}`)) this.panels.delete(key);
      }
    };
  }

  /** Read a root's comments again. A failure shows them as unavailable. */
  async refresh(rootId: string): Promise<void> {
    // A root no viewer shows is not read back into the store, e.g. after a write
    // that finished once its last viewer had closed.
    if (!this.viewerCounts.has(rootId)) return;
    const read = ++this.readCounter;
    this.latestRead.set(rootId, read);
    try {
      const threads = await backendAdapter.getRootComments(rootId);
      if (this.latestRead.get(rootId) !== read) return;
      this.forget(rootId);
      for (const thread of threads) {
        remember(this.knownTargets, thread.targetId, rootId);
        if (thread.range) remember(this.rangeTargets, thread.targetId, rootId);
        remember(this.knownIds, thread.comment.id, rootId);
        for (const reply of thread.replies) remember(this.knownIds, reply.id, rootId);
      }
      // Highlights still shown stay drawn until their new read replaces them.
      this.dropUnshownHighlights();
      this.roots.set(rootId, { status: 'ready', threads });
      const withRanges = new Set(threads.filter((t) => t.range).map((t) => t.targetId));
      for (const nodeId of withRanges) void this.readHighlights(nodeId);
    } catch (error) {
      if (this.latestRead.get(rootId) !== read) return;
      log.error(`Could not read the comments under ${rootId}:`, error);
      this.roots.set(rootId, { status: 'unavailable' });
    }
  }

  /** Read every shown root again, after a change that may have moved comments between nodes. */
  refreshAll(): void {
    for (const rootId of this.viewerCounts.keys()) this.scheduleRefresh(rootId);
  }

  /**
   * A node event from another client. A comment or reply that was created, or one
   * this store shows that changed or went, makes the roots it may belong to read again.
   * A new comment's target is not in the event, so every shown root reads again.
   */
  noteCommentEvent(id: string, nodeType: string | undefined): void {
    const knownRoots = this.knownIds.get(id);
    if (knownRoots) {
      for (const root of knownRoots) this.scheduleRefresh(root);
      return;
    }
    if (isA(nodeType, 'comment') || isA(nodeType, 'comment-reply')) this.refreshAll();
  }

  /**
   * A node was deleted, here or by another client. Deleting a node deletes the comments
   * on it, so a root showing comments on it, or showing it as a comment, reads again.
   */
  noteNodeDeleted(id: string): void {
    for (const map of [this.knownTargets, this.knownIds]) {
      for (const root of map.get(id) ?? []) this.scheduleRefresh(root);
    }
  }

  /**
   * A node's text changed, here or in another client. The highlights of the range
   * comments on it move or are lost, so the roots that show them read again.
   */
  noteNodeChanged(id: string): void {
    for (const root of this.rangeTargets.get(id) ?? []) this.scheduleRefresh(root);
  }

  /** Read a node's displayed text and highlights. A failure draws none. */
  private async readHighlights(nodeId: string): Promise<void> {
    const read = ++this.readCounter;
    this.latestHighlightsRead.set(nodeId, read);
    try {
      const found = await backendAdapter.getHighlights(nodeId);
      if (this.latestHighlightsRead.get(nodeId) !== read || !this.rangeTargets.has(nodeId)) return;
      this.highlights.set(nodeId, found);
    } catch (error) {
      if (this.latestHighlightsRead.get(nodeId) !== read) return;
      log.error(`Could not read the highlights of ${nodeId}:`, error);
      this.highlights.delete(nodeId);
    }
  }

  /** Drop what a root's last read recorded, leaving what other roots read. */
  private forget(rootId: string): void {
    for (const map of [this.knownIds, this.knownTargets, this.rangeTargets]) {
      for (const [id, roots] of map) {
        roots.delete(rootId);
        if (roots.size === 0) map.delete(id);
      }
    }
  }

  /** A node no shown root has range comments on draws no highlights. */
  private dropUnshownHighlights(): void {
    for (const nodeId of [...this.highlights.keys()]) {
      if (!this.rangeTargets.has(nodeId)) this.highlights.delete(nodeId);
    }
  }

  /**
   * After this window's own write under a root: read that root now, and the other shown
   * roots soon, since the node written to may be shown under them too.
   */
  private async afterWrite(rootId: string): Promise<void> {
    for (const other of this.viewerCounts.keys()) {
      if (other !== rootId) this.scheduleRefresh(other);
    }
    await this.refresh(rootId);
  }

  private scheduleRefresh(rootId: string): void {
    this.pendingRefresh.add(rootId);
    if (this.refreshTimer !== null) return;
    this.refreshTimer = setTimeout(() => {
      this.refreshTimer = null;
      const roots = [...this.pendingRefresh];
      this.pendingRefresh.clear();
      for (const root of roots) if (this.viewerCounts.has(root)) void this.refresh(root);
    }, REFRESH_DELAY_MS);
  }

  // --- The panel -------------------------------------------------------------

  /** The open panel of a pane's viewer on a root, or undefined when it is closed. */
  panel(paneId: string, rootId: string): CommentsPanelState | undefined {
    return this.panels.get(panelKey(paneId, rootId));
  }

  /** Open the panel on a node, optionally marking one of its comments as open. */
  openPanel(
    paneId: string,
    rootId: string,
    targetId: string,
    activeCommentId: string | null = null,
    align = true
  ): void {
    this.panels.set(panelKey(paneId, rootId), {
      targetId,
      activeCommentId,
      align,
      selection: null
    });
  }

  /** Open the panel on a node to comment on text selected in it. */
  openPanelOnSelection(
    paneId: string,
    rootId: string,
    targetId: string,
    selection: CommentRange
  ): void {
    this.panels.set(panelKey(paneId, rootId), {
      targetId,
      activeCommentId: null,
      align: true,
      selection
    });
  }

  closePanel(paneId: string, rootId: string): void {
    this.panels.delete(panelKey(paneId, rootId));
  }

  /** Open the panel on the root itself, or close it when it is open. */
  togglePanel(paneId: string, rootId: string): void {
    if (this.panel(paneId, rootId)) this.closePanel(paneId, rootId);
    else this.openPanel(paneId, rootId, rootId);
  }

  // --- Writes ----------------------------------------------------------------

  /**
   * Add a comment on a whole node, or on text selected in it, then read the root again.
   * Returns the new comment's id.
   */
  async addComment(
    rootId: string,
    targetId: string,
    content: string,
    selection: CommentRange | null = null
  ): Promise<string> {
    const created = await backendAdapter.createComment(targetId, content, selection);
    await this.afterWrite(rootId);
    return created.id;
  }

  async reply(rootId: string, commentId: string, content: string): Promise<void> {
    await backendAdapter.replyToComment(commentId, content);
    await this.afterWrite(rootId);
  }

  /** Replace a comment's or a reply's text, at the version shown. */
  async edit(rootId: string, id: string, version: number, content: string): Promise<void> {
    await backendAdapter.editComment(id, content, version);
    await this.afterWrite(rootId);
  }

  /** Delete a comment with its replies, or one reply, at the version shown. */
  async remove(rootId: string, id: string, version: number): Promise<void> {
    await backendAdapter.deleteComment(id, version);
    await this.afterWrite(rootId);
  }
}

export const commentsStore = new CommentsStore();

// Comments shown as unavailable while the daemon was away are read again when it is back.
onDaemonReconnect(() => commentsStore.refreshAll());
