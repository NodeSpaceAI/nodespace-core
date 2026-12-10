/**
 * While a node's name is being edited in the viewer header, the node counts
 * as being edited for skillComparisons, so a skill's close skills stay hidden
 * until the rename's typing is done. Leaving the header, or closing the
 * viewer while in it, ends that.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import BaseNodeViewerInContext from '../fixtures/base-node-viewer-in-context.svelte';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
import type { Node } from '$lib/types/node';

const SKILL_ID = 'name-editing-skill';

function header(container: HTMLElement): HTMLInputElement {
  const input = container.querySelector<HTMLInputElement>('input[aria-label="Page title"]');
  if (!input) throw new Error('viewer header not rendered');
  return input;
}

describe('BaseNodeViewer header editing a skill name', () => {
  beforeEach(() => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('offline')));
    sharedNodeStore.setNode(
      {
        id: SKILL_ID,
        nodeType: 'skill',
        content: 'Expense reports',
        version: 1,
        createdAt: '2026-01-01T00:00:00Z',
        modifiedAt: '2026-01-01T00:00:00Z',
        properties: {},
        lifecycleStatus: 'active',
        mentions: [],
        useFor: 'File an expense report'
      } as unknown as Node,
      { type: 'database', reason: 'test' }
    );
  });

  afterEach(() => {
    cleanup();
    structureTree.removeNode(SKILL_ID);
    skillComparisons.clear();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('counts the skill as being edited while the header has focus', async () => {
    const { container } = render(BaseNodeViewerInContext, { props: { nodeId: SKILL_ID } });
    await waitFor(() => expect(header(container).value).toBe('Expense reports'));

    await fireEvent.focus(header(container));
    await waitFor(() => expect(skillComparisons.isEditing(SKILL_ID)).toBe(true));

    await fireEvent.blur(header(container));
    await waitFor(() => expect(skillComparisons.isEditing(SKILL_ID)).toBe(false));
  });

  it('ends the editing when the viewer closes with the header focused', async () => {
    const { container, unmount } = render(BaseNodeViewerInContext, { props: { nodeId: SKILL_ID } });
    await waitFor(() => expect(header(container).value).toBe('Expense reports'));
    await fireEvent.focus(header(container));
    await waitFor(() => expect(skillComparisons.isEditing(SKILL_ID)).toBe(true));

    unmount();

    expect(skillComparisons.isEditing(SKILL_ID)).toBe(false);
  });
});
