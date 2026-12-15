/**
 * A node in a viewer draws its range comments' highlights, opens a comment when its
 * highlight is clicked, and offers Comment on text selected in it, which opens the
 * Comments panel with the selection. Drawing them reads; it writes nothing.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import type { CommentThread, NodeHighlights } from '$lib/types';

const range = { start: 5, end: 15, quote: 'two-factor' };
const content = 'plan **two-factor** setup';
const displayedText = 'plan two-factor setup';

const mockGetRootComments = vi.fn<(rootId: string) => Promise<CommentThread[]>>();
const mockGetHighlights = vi.fn<(nodeId: string) => Promise<NodeHighlights>>();
const writes = vi.fn();
vi.mock('$lib/services/backend-adapter', () => ({
  backendAdapter: {
    getRootComments: (rootId: string) => mockGetRootComments(rootId),
    getHighlights: (nodeId: string) => mockGetHighlights(nodeId),
    createComment: (...args: unknown[]) => writes(...args),
    updateNode: (...args: unknown[]) => writes(...args),
    createNode: (...args: unknown[]) => writes(...args)
  }
}));

import BaseNodeInCommentsView from '../fixtures/base-node-in-comments-view.svelte';
import { commentsStore } from '$lib/stores/comments.svelte';

const onRange: CommentThread = {
  comment: {
    id: 'c1',
    nodeType: 'comment',
    content: 'Can this wait?',
    version: 1,
    createdAt: '2026-12-01T10:00:00Z',
    modifiedAt: '2026-12-01T10:00:00Z',
    properties: {},
    lifecycleStatus: 'active'
  },
  targetId: 'n1',
  range,
  highlight: range,
  highlightLost: false,
  replies: [],
  authors: {},
  locked: []
};

let detach: (() => void) | null = null;

async function show() {
  detach = commentsStore.attach('root');
  const result = render(BaseNodeInCommentsView, {
    props: { nodeId: 'n1', content, rootId: 'root', paneId: 'pane' }
  });
  await waitFor(() => expect(commentsStore.highlightsOn('n1')).toBeDefined());
  return result;
}

describe('BaseNode range comments', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockGetRootComments.mockResolvedValue([onRange]);
    mockGetHighlights.mockResolvedValue({
      displayedText,
      highlights: [{ commentId: 'c1', range, highlight: range }]
    });
    // jsdom lays nothing out; the popover's place is not what is checked here.
    Range.prototype.getBoundingClientRect = () => new DOMRect(10, 20, 30, 10);
  });

  afterEach(() => {
    cleanup();
    commentsStore.closePanel('pane', 'root');
    detach?.();
    detach = null;
    window.getSelection()?.removeAllRanges();
  });

  it('draws the highlight, and clicking it opens its comment without editing', async () => {
    const { container } = await show();
    const mark = await waitFor(() => {
      const found = container.querySelector('mark[data-comment-id="c1"]');
      expect(found?.textContent).toBe('two-factor');
      return found as HTMLElement;
    });

    await fireEvent.click(mark);

    expect(commentsStore.panel('pane', 'root')).toMatchObject({
      targetId: 'n1',
      activeCommentId: 'c1'
    });
    expect(container.querySelector('textarea')).toBeNull();
    expect(writes).not.toHaveBeenCalled();
  });

  it('offers Comment on selected text and opens the panel with the selection', async () => {
    const { container, findByRole } = await show();
    const view = container.querySelector('.node__content--view') as HTMLElement;
    const walker = document.createTreeWalker(view, NodeFilter.SHOW_TEXT);
    let first = walker.nextNode() as Text;
    while (!first.data.startsWith('plan')) first = walker.nextNode() as Text;
    const selection = window.getSelection()!;
    const selected = document.createRange();
    selected.setStart(first, 0);
    selected.setEnd(first, 4);
    selection.removeAllRanges();
    selection.addRange(selected);

    await fireEvent.click(view);
    await fireEvent.click(await findByRole('button', { name: 'Comment' }));

    expect(commentsStore.panel('pane', 'root')).toMatchObject({
      targetId: 'n1',
      selection: { start: 0, end: 4, quote: 'plan' }
    });
    expect(container.querySelector('[data-comment-offer]')).toBeNull();
    expect(writes).not.toHaveBeenCalled();
  });
});
