/**
 * An outline row depends on its own node only.
 *
 * Rows read their node from the store by id (readRowNode, through RowNode's $derived).
 * Editing one node's content must therefore re-evaluate that row's derived node and no
 * other row's. The counter is a spy on readRowNode: one call per evaluation of a row's
 * derived node, tagged by the id it read.
 */
import { describe, it, expect, beforeAll, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';
import '../../app.css';
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

const reads = vi.hoisted(() => ({ ids: [] as string[] }));
vi.mock('$lib/design/components/row-node-read', async (importOriginal) => {
  const actual = await importOriginal<typeof import('$lib/design/components/row-node-read')>();
  return {
    ...actual,
    readRowNode: (id: string) => {
      reads.ids.push(id);
      return actual.readRowNode(id);
    }
  };
});

import BaseNodeViewerInPane from '../fixtures/base-node-viewer-in-pane.svelte';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { focusManager } from '$lib/services/focus-manager.svelte';
import { pluginRegistry } from '$lib/plugins/index';
import { registerCorePlugins } from '$lib/plugins/core-plugins';
import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';
import type { Node } from '$lib/types';

if (!pluginRegistry.hasPlugin('text')) {
  registerCorePlugins(pluginRegistry);
}

const VIEWED = '22222222-0000-4000-8000-000000000000';
const IDS = ['a', 'b', 'c'].map((c) => `22222222-0000-4000-8000-00000000000${c}`);
const [A, B, C] = IDS;

function node(id: string, content: string): Node {
  return {
    id,
    nodeType: 'text',
    content,
    version: 1,
    createdAt: '2026-01-01T00:00:00Z',
    modifiedAt: '2026-01-01T00:00:00Z',
    properties: {},
    lifecycleStatus: 'active',
    mentions: []
  } as unknown as Node;
}

const readsOf = (id: string) => reads.ids.filter((read) => read === id).length;

describe('outline rows depend on their own node only (browser mode)', () => {
  let host: HTMLElement | undefined;

  beforeAll(async () => {
    await pluginRegistry.getNodeComponent('text');
  });

  beforeEach(() => {
    sharedNodeStore.clearAll();
    structureTree.clear();
    focusManager.clearEditing();
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('offline')));
    sharedNodeStore.setNode(node(VIEWED, 'Viewed page'), { type: 'database', reason: 'seed' });
    IDS.forEach((id, i) => {
      sharedNodeStore.setNode(node(id, `row ${i}`), { type: 'database', reason: 'seed' });
      structureTree.__testOnly_addChild({ parentId: VIEWED, childId: id, order: i + 1 });
    });
  });

  afterEach(() => {
    cleanup();
    host?.remove();
    host = undefined;
    structureTree.clear();
    sharedNodeStore.clearAll();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  async function mountViewer(): Promise<HTMLElement> {
    const el = document.createElement('div');
    el.style.width = '640px';
    el.style.height = '800px';
    document.body.appendChild(el);
    render(BaseNodeViewerInPane, { target: el, props: { nodeId: VIEWED, paneId: DEFAULT_PANE_ID } });
    await waitFor(() => expect(el.querySelectorAll('.node-container')).toHaveLength(3));
    return el;
  }

  it('editing one node re-evaluates that row and no other row', async () => {
    host = await mountViewer();
    expect(host.textContent).toContain('row 0');

    reads.ids.length = 0;
    sharedNodeStore.updateNode(
      A,
      { content: 'row 0 edited' },
      { type: 'viewer', viewerId: 'test-edit' },
      { skipPersistence: true }
    );
    await waitFor(() => expect(host?.textContent).toContain('row 0 edited'));

    // the edited row re-read its node, which shows the counter is wired to the read path ...
    expect(readsOf(A)).toBeGreaterThan(0);
    // ... and the other rows' derived nodes were not evaluated again
    expect(readsOf(B)).toBe(0);
    expect(readsOf(C)).toBe(0);
  });

  it('does not re-evaluate the other rows on every keystroke either', async () => {
    host = await mountViewer();

    reads.ids.length = 0;
    for (const text of ['row 0 a', 'row 0 ab', 'row 0 abc']) {
      sharedNodeStore.updateNode(
        A,
        { content: text },
        { type: 'viewer', viewerId: 'test-edit' },
        { skipPersistence: true }
      );
      await waitFor(() => expect(host?.textContent).toContain(text));
    }

    expect(readsOf(A)).toBeGreaterThanOrEqual(3);
    expect(readsOf(B)).toBe(0);
    expect(readsOf(C)).toBe(0);
  });
});
