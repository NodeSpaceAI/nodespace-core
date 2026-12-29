/**
 * Pressing Enter on a brand-new, empty page promotes the viewer-local placeholder to a
 * real node. The write to the shared node store and the structure tree must wait for the
 * next tick: doing it during the keystroke's render makes subscribers mutate state and
 * Svelte throws `state_unsafe_mutation`. The new sibling reads the promoted node back out
 * of the store, so it must be created only after that write.
 *
 * Mounts the real BaseNodeViewer; only the row editor is a stand-in that presses Enter.
 */
/* global ErrorEvent */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';
import { tick } from 'svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

vi.mock('$lib/design/components/base-node.svelte', async () => {
  return await import('../fixtures/fake-base-node-enter.svelte');
});

import BaseNodeViewerInContext from '../fixtures/base-node-viewer-in-context.svelte';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { buildNode } from '../helpers/builders';

const PAGE_ID = 'enter-empty-page';

function rowIds(container: HTMLElement): string[] {
  return Array.from(container.querySelectorAll('[data-testid="fake-row"]')).map(
    (el) => el.getAttribute('data-node-id') as string
  );
}

describe('BaseNodeViewer: Enter on a brand-new empty page', () => {
  beforeEach(() => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('offline')));
    sharedNodeStore.setNode(buildNode({ id: PAGE_ID, nodeType: 'text', content: 'Empty page' }), {
      type: 'database',
      reason: 'test'
    });
  });

  afterEach(() => {
    cleanup();
    structureTree.removeNode(PAGE_ID);
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('writes the promoted node only after a tick, then creates the new sibling', async () => {
    const unsafeMutation = vi.fn();
    const onError = (e: ErrorEvent) => unsafeMutation(e.message);
    window.addEventListener('error', onError);

    const { container } = render(BaseNodeViewerInContext, { props: { nodeId: PAGE_ID } });
    await waitFor(() => expect(rowIds(container)).toHaveLength(1));
    const placeholderId = rowIds(container)[0];
    expect(sharedNodeStore.getNode(placeholderId)).toBeUndefined();

    const setNode = vi.spyOn(sharedNodeStore, 'setNode');
    const press = container.querySelector('[data-testid="press-enter"]') as HTMLElement;
    press.click(); // synchronous: fireEvent would also await the next tick

    // Synchronously after the keystroke: nothing has been written to the store.
    expect(setNode).not.toHaveBeenCalled();
    expect(sharedNodeStore.getNode(placeholderId)).toBeUndefined();

    await tick();
    await waitFor(() => expect(rowIds(container).length).toBe(2));

    // After the tick: the promoted node is in the store under the page, and the sibling
    // was created after it.
    expect(setNode.mock.calls[0][0].id).toBe(placeholderId);
    expect(setNode.mock.calls[0][2]).toBe(false);
    expect(sharedNodeStore.getNode(placeholderId)).toBeDefined();
    const [first, second] = rowIds(container);
    expect(first).toBe(placeholderId);
    expect(second).not.toBe(placeholderId);
    expect(sharedNodeStore.getNode(second)).toBeDefined();
    expect(unsafeMutation).not.toHaveBeenCalled();

    window.removeEventListener('error', onError);
  });
});
