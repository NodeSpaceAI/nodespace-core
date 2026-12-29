/**
 * Comments store: one read per root shared by every viewer of it, counts per node,
 * an unreachable daemon shown as unavailable (never as none), a re-read after each
 * of this window's own writes, and re-reads driven by other clients' events.
 */

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import type { CommentRange, CommentThread, Node, NodeHighlights } from '$lib/types';

const mockGetRootComments = vi.fn<(rootId: string) => Promise<CommentThread[]>>();
const mockCreateComment =
  vi.fn<(targetId: string, content: string, selection?: CommentRange | null) => Promise<Node>>();
const mockGetHighlights = vi.fn<(nodeId: string) => Promise<NodeHighlights>>();
const mockReply = vi.fn<(commentId: string, content: string) => Promise<Node>>();
const mockEdit = vi.fn<(id: string, content: string, version: number) => Promise<Node>>();
const mockDelete = vi.fn<(id: string, version: number) => Promise<unknown>>();
vi.mock('$lib/services/backend-adapter', () => ({
  backendAdapter: {
    getRootComments: (rootId: string) => mockGetRootComments(rootId),
    createComment: (targetId: string, content: string, selection?: CommentRange | null) =>
      mockCreateComment(targetId, content, selection),
    getHighlights: (nodeId: string) => mockGetHighlights(nodeId),
    replyToComment: (commentId: string, content: string) => mockReply(commentId, content),
    editComment: (id: string, content: string, version: number) => mockEdit(id, content, version),
    deleteComment: (id: string, version: number) => mockDelete(id, version)
  }
}));

import { CommentsStore, countThreads } from '$lib/stores/comments.svelte';
import { buildNode } from '../helpers/builders';

function node(id: string, nodeType = 'comment', content = id): Node {
  return buildNode({
    id,
    nodeType,
    content,
    createdAt: '2026-12-01T10:00:00Z',
    modifiedAt: '2026-12-01T10:00:00Z'
  });
}

function thread(id: string, targetId: string, replies: string[] = []): CommentThread {
  return {
    comment: node(id),
    targetId,
    range: null,
    highlight: null,
    highlightLost: false,
    replies: replies.map((r) => node(r, 'comment')),
    authors: {},
    locked: []
  };
}

async function settle() {
  await vi.runAllTimersAsync();
}

describe('CommentsStore', () => {
  let store: CommentsStore;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    store = new CommentsStore();
    mockGetRootComments.mockResolvedValue([]);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('reads a root once for every viewer showing it, and drops it when the last one closes', async () => {
    mockGetRootComments.mockResolvedValue([thread('c1', 'root', ['r1']), thread('c2', 'child')]);
    const detachA = store.attach('root');
    const detachB = store.attach('root');
    await settle();

    expect(mockGetRootComments).toHaveBeenCalledTimes(1);
    expect(store.countOn('root', 'root')).toBe(2);
    expect(store.countOn('root', 'child')).toBe(1);
    expect(store.countOn('root', 'other')).toBe(0);

    detachA();
    expect(store.get('root')?.status).toBe('ready');
    detachB();
    expect(store.get('root')).toBeUndefined();
  });

  it('shows an unreachable daemon as unavailable, not as no comments', async () => {
    mockGetRootComments.mockRejectedValue(new Error('daemon unreachable'));
    store.attach('root');
    await settle();

    expect(store.get('root')).toEqual({ status: 'unavailable' });
  });

  it('reads the root again after each of its own writes', async () => {
    store.attach('root');
    await settle();
    mockCreateComment.mockResolvedValue(node('c1'));
    mockGetRootComments.mockResolvedValue([thread('c1', 'child')]);

    await store.addComment('root', 'child', 'Looks right');

    expect(mockCreateComment).toHaveBeenCalledWith('child', 'Looks right', null);
    expect(store.threadsOn('root', 'child').map((t) => t.comment.id)).toEqual(['c1']);
  });

  it('does not let a slow earlier read overwrite a newer one', async () => {
    store.attach('root');
    await settle();
    let resolveSlow: (threads: CommentThread[]) => void = () => {};
    mockGetRootComments.mockReturnValueOnce(new Promise((r) => (resolveSlow = r)));
    mockGetRootComments.mockResolvedValueOnce([thread('new', 'root')]);

    const slow = store.refresh('root');
    await store.refresh('root');
    resolveSlow([thread('old', 'root')]);
    await slow;

    expect(store.threadsOn('root', 'root').map((t) => t.comment.id)).toEqual(['new']);
  });

  it("re-reads on another client's new comment, and on a change to a comment it shows", async () => {
    mockGetRootComments.mockResolvedValue([thread('c1', 'child', ['r1'])]);
    store.attach('root');
    await settle();
    mockGetRootComments.mockClear();

    store.noteCommentEvent('some-text-node', 'text');
    await settle();
    expect(mockGetRootComments).not.toHaveBeenCalled();

    store.noteCommentEvent('r1', undefined);
    await settle();
    expect(mockGetRootComments).toHaveBeenCalledTimes(1);

    store.noteCommentEvent('brand-new', 'comment');
    store.noteCommentEvent('brand-new-reply', 'comment');
    await settle();
    expect(mockGetRootComments).toHaveBeenCalledTimes(2);
  });

  it('re-reads a root when a node its comments are on is deleted', async () => {
    mockGetRootComments.mockResolvedValue([thread('c1', 'child')]);
    store.attach('root');
    await settle();
    mockGetRootComments.mockClear();

    store.noteNodeDeleted('unrelated');
    await settle();
    expect(mockGetRootComments).not.toHaveBeenCalled();

    store.noteNodeDeleted('child');
    await settle();
    expect(mockGetRootComments).toHaveBeenCalledTimes(1);
  });

  it('keeps a comment shown under two roots live in both, and in the other after one closes', async () => {
    // A page and, in another pane, a node of it opened as its own page: both show c1.
    mockGetRootComments.mockResolvedValue([thread('c1', 'task')]);
    store.attach('page');
    const detachTask = store.attach('task');
    await settle();
    mockGetRootComments.mockClear();

    store.noteCommentEvent('c1', undefined);
    await settle();
    expect(mockGetRootComments.mock.calls.map((c) => c[0]).sort()).toEqual(['page', 'task']);

    detachTask();
    mockGetRootComments.mockClear();
    store.noteCommentEvent('c1', undefined);
    store.noteNodeDeleted('task');
    await settle();
    expect(mockGetRootComments.mock.calls.map((c) => c[0])).toEqual(['page']);
  });

  it('never applies a read from an earlier viewer of a root after it is shown again', async () => {
    let resolveOld: (threads: CommentThread[]) => void = () => {};
    let resolveNew: (threads: CommentThread[]) => void = () => {};
    mockGetRootComments
      .mockReturnValueOnce(new Promise((r) => (resolveOld = r)))
      .mockReturnValueOnce(new Promise((r) => (resolveNew = r)));

    const detach = store.attach('root');
    detach();
    store.attach('root');
    resolveNew([thread('new', 'root')]);
    await settle();
    resolveOld([thread('old', 'root')]);
    await settle();

    expect(store.threadsOn('root', 'root').map((t) => t.comment.id)).toEqual(['new']);
  });

  it("closes a root's panels in every pane once no viewer shows it", () => {
    const detach = store.attach('root');
    store.attach('other');
    store.openPanel('pane-1', 'root', 'child');
    store.openPanel('pane-2', 'root', 'root');
    store.openPanel('pane-1', 'other', 'other');

    detach();

    expect(store.panel('pane-1', 'root')).toBeUndefined();
    expect(store.panel('pane-2', 'root')).toBeUndefined();
    expect(store.panel('pane-1', 'other')).toBeDefined();
  });

  it('after a write under one root, reads the other shown roots too', async () => {
    store.attach('page');
    store.attach('task');
    await settle();
    mockGetRootComments.mockClear();
    mockCreateComment.mockResolvedValue(node('c9'));

    await store.addComment('task', 'task', 'New');
    await settle();

    expect(mockGetRootComments.mock.calls.map((c) => c[0]).sort()).toEqual(['page', 'task']);
  });

  it('does not read a root back in after a write that finishes once nobody shows it', async () => {
    const detach = store.attach('root');
    await settle();
    let finish: (n: Node) => void = () => {};
    mockCreateComment.mockReturnValue(new Promise((r) => (finish = r)));
    mockGetRootComments.mockClear();

    const write = store.addComment('root', 'root', 'Late');
    detach();
    finish(node('c9'));
    await write;
    await settle();

    expect(mockGetRootComments).not.toHaveBeenCalled();
    expect(store.get('root')).toBeUndefined();
  });

  it('keeps one panel per pane and root, opening on the root when toggled', () => {
    store.togglePanel('pane-1', 'root');
    expect(store.panel('pane-1', 'root')).toEqual({
      targetId: 'root',
      activeCommentId: null,
      align: true,
      selection: null
    });
    expect(store.panel('pane-2', 'root')).toBeUndefined();

    store.openPanel('pane-1', 'root', 'child', 'c1', false);
    expect(store.panel('pane-1', 'root')?.targetId).toBe('child');

    store.togglePanel('pane-1', 'root');
    expect(store.panel('pane-1', 'root')).toBeUndefined();
  });

  describe('range comments', () => {
    const quick: CommentRange = { start: 4, end: 9, quote: 'quick' };
    const onRange = (id: string, targetId: string): CommentThread => ({
      ...thread(id, targetId),
      range: quick,
      highlight: quick
    });
    const highlightsOf = (text: string): NodeHighlights => ({
      displayedText: text,
      highlights: [{ commentId: 'c1', range: quick, highlight: quick }]
    });

    it('reads the highlights of each node with range comments, and of no other', async () => {
      mockGetRootComments.mockResolvedValue([onRange('c1', 'child'), thread('c2', 'other')]);
      mockGetHighlights.mockResolvedValue(highlightsOf('the quick fox'));
      store.attach('root');
      await settle();

      expect(mockGetHighlights.mock.calls).toEqual([['child']]);
      expect(store.highlightsOn('child')).toEqual(highlightsOf('the quick fox'));
      expect(store.highlightsOn('other')).toBeUndefined();
    });

    it("reads them again when the node's text changes, and drops them with the comment", async () => {
      mockGetRootComments.mockResolvedValue([onRange('c1', 'child')]);
      mockGetHighlights.mockResolvedValue(highlightsOf('the quick fox'));
      store.attach('root');
      await settle();

      mockGetHighlights.mockResolvedValue(highlightsOf('a quick fox'));
      store.noteNodeChanged('child');
      store.noteNodeChanged('unrelated');
      await settle();
      expect(mockGetRootComments).toHaveBeenCalledTimes(2);
      expect(store.highlightsOn('child')?.displayedText).toBe('a quick fox');

      mockGetRootComments.mockResolvedValue([]);
      await store.refresh('root');
      expect(store.highlightsOn('child')).toBeUndefined();
    });

    it('keeps them drawn while a read of them again is pending', async () => {
      mockGetRootComments.mockResolvedValue([onRange('c1', 'child')]);
      mockGetHighlights.mockResolvedValue(highlightsOf('the quick fox'));
      store.attach('root');
      await settle();

      let answer: (value: NodeHighlights) => void = () => {};
      mockGetHighlights.mockReturnValue(
        new Promise<NodeHighlights>((resolve) => (answer = resolve))
      );
      await store.refresh('root');
      expect(store.highlightsOn('child')?.displayedText).toBe('the quick fox');

      answer(highlightsOf('a quick fox'));
      await settle();
      expect(store.highlightsOn('child')?.displayedText).toBe('a quick fox');
    });

    it('draws none when they cannot be read', async () => {
      mockGetRootComments.mockResolvedValue([onRange('c1', 'child')]);
      mockGetHighlights.mockRejectedValue(new Error('daemon away'));
      store.attach('root');
      await settle();
      expect(store.highlightsOn('child')).toBeUndefined();
    });

    it('opens the panel on a selection and adds the comment on it', async () => {
      store.attach('root');
      await settle();
      store.openPanelOnSelection('pane-1', 'root', 'child', quick);
      expect(store.panel('pane-1', 'root')).toEqual({
        targetId: 'child',
        activeCommentId: null,
        align: true,
        selection: quick
      });

      mockCreateComment.mockResolvedValue(node('c9'));
      const id = await store.addComment('root', 'child', 'Why?', quick);
      expect(id).toBe('c9');
      expect(mockCreateComment).toHaveBeenCalledWith('child', 'Why?', quick);
    });
  });

  it('counts a comment and each of its replies', () => {
    expect(countThreads([thread('a', 'x', ['r1', 'r2']), thread('b', 'x')])).toBe(4);
  });
});
