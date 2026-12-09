/**
 * A comment is never a page of its own: following a link to a comment or a reply
 * opens the root the comment's node is under, with the Comments panel open at that
 * node and the comment marked.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import { getNavigationService } from '$lib/services/navigation-service';
import { navigationStore } from '$lib/stores/navigation.svelte';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { backendAdapter } from '$lib/services/backend-adapter';
import { commentsStore } from '$lib/stores/comments.svelte';
import type { Node } from '$lib/types/node';

const ROOT_ID = 'nav-comment-root';
const CHILD_ID = 'nav-comment-child';
const COMMENT_ID = 'nav-comment';
const REPLY_ID = 'nav-comment-reply';
const databaseSource = { type: 'database' as const, reason: 'test' };

function node(id: string, nodeType: string, content: string): Node {
  return {
    id,
    nodeType,
    content,
    version: 1,
    createdAt: '2026-01-01T00:00:00Z',
    modifiedAt: '2026-01-01T00:00:00Z',
    properties: {},
    lifecycleStatus: 'active'
  };
}

describe('following a link to a comment', () => {
  beforeEach(() => {
    navigationStore.resetTabState();
    sharedNodeStore.setNode(node(ROOT_ID, 'text', 'Plan'), databaseSource);
    sharedNodeStore.setNode(node(CHILD_ID, 'text', 'Ship it'), databaseSource);
    structureTree.addInMemoryRelationship(ROOT_ID, CHILD_ID, 1);
    const comments: Record<string, Node> = {
      [COMMENT_ID]: node(COMMENT_ID, 'comment', 'Which week?'),
      [REPLY_ID]: node(REPLY_ID, 'comment-reply', 'The second')
    };
    vi.spyOn(backendAdapter, 'getNode').mockImplementation(async (id) => comments[id] ?? null);
    vi.spyOn(backendAdapter, 'getCommentTarget').mockResolvedValue({
      commentId: COMMENT_ID,
      targetId: CHILD_ID
    });
    vi.stubGlobal('requestAnimationFrame', (cb: () => void) => {
      cb();
      return 0;
    });
  });

  afterEach(() => {
    commentsStore.closePanel(navigationStore.state.activePaneId, ROOT_ID);
    structureTree.removeNode(CHILD_ID);
    structureTree.removeNode(ROOT_ID);
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it.each([
    ['comment', COMMENT_ID],
    ['reply', REPLY_ID]
  ])('opens the root with the panel at the comment, for a %s', async (_kind, linkId) => {
    const activeTabId = navigationStore.state.activeTabIds[navigationStore.state.activePaneId];

    await getNavigationService().navigateToNode(linkId, false);

    const active = navigationStore.state.tabs.find((t) => t.id === activeTabId);
    expect(active?.content?.nodeId).toBe(ROOT_ID);
    expect(commentsStore.panel(navigationStore.state.activePaneId, ROOT_ID)).toEqual({
      targetId: CHILD_ID,
      activeCommentId: COMMENT_ID,
      align: true,
      selection: null
    });
  });

  it('opens nothing when the comment cannot be resolved', async () => {
    vi.mocked(backendAdapter.getCommentTarget).mockRejectedValue(new Error('gone'));
    const activeTabId = navigationStore.state.activeTabIds[navigationStore.state.activePaneId];
    const before = navigationStore.state.tabs.find((t) => t.id === activeTabId)?.content?.nodeId;

    await getNavigationService().navigateToNode(COMMENT_ID, false);

    const after = navigationStore.state.tabs.find((t) => t.id === activeTabId)?.content?.nodeId;
    expect(after).toBe(before);
    expect(commentsStore.panel(navigationStore.state.activePaneId, ROOT_ID)).toBeUndefined();
  });
});
