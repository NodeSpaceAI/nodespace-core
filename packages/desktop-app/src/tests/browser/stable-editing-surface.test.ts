/// <reference types="@vitest/browser/providers/playwright" />
/**
 * A row keeps its textarea when its node's type changes, in a real browser (Chromium and
 * WebKit): typing a heading or checkbox marker converts the row, and the same element
 * stays mounted, so its native undo history and an IME composition in progress survive
 * ([An explicit edit session owns a focused node's draft and caret](nodespace://502f49b8-b2ec-43a5-b939-86051b5ba5bc)).
 *
 * The keystrokes are real key events. The IME sequence is real in Chromium, driven
 * through the DevTools protocol; Playwright offers no way to drive an input method in
 * WebKit, so there the same sequence is dispatched as composition events, which exercises
 * the app's handling of them but not the engine's own composition state.
 */
import { describe, it, expect, beforeAll, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';
import { cdp, server, userEvent } from '@vitest/browser/context';
import '../../app.css';
import { mockTauriCore } from '../helpers/mock-tauri-core';

const mockInvoke = vi.fn();
vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...args: unknown[]) => mockInvoke(...args) })
);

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
const A = '22222222-0000-4000-8000-00000000000a';

function node(id: string, content: string, nodeType = 'text'): Node {
  return {
    id,
    nodeType,
    content,
    version: 1,
    createdAt: '2026-01-01T00:00:00Z',
    modifiedAt: '2026-01-01T00:00:00Z',
    properties: {},
    lifecycleStatus: 'active',
    mentions: []
  } as unknown as Node;
}

const textareaFor = (host: HTMLElement, id: string) =>
  host.querySelector<HTMLTextAreaElement>(`#textarea__${DEFAULT_PANE_ID}__${id}`);

async function mountRow(content: string): Promise<{ host: HTMLElement; ta: HTMLTextAreaElement }> {
  sharedNodeStore.setNode(node(VIEWED, 'Viewed page'), { type: 'database', reason: 'seed' });
  sharedNodeStore.setNode(node(A, content), { type: 'database', reason: 'seed' });
  structureTree.__testOnly_addChild({ parentId: VIEWED, childId: A, order: 1 });

  const host = document.createElement('div');
  host.style.width = '640px';
  host.style.height = '400px';
  document.body.appendChild(host);
  render(BaseNodeViewerInPane, { target: host, props: { nodeId: VIEWED, paneId: DEFAULT_PANE_ID } });
  await waitFor(() => expect(host.querySelector('.node-container')).toBeTruthy());

  focusManager.focusNode(A, DEFAULT_PANE_ID);
  const ta = await waitFor(() => {
    const el = textareaFor(host, A);
    expect(el).toBeTruthy();
    return el as HTMLTextAreaElement;
  });
  ta.focus();
  await waitFor(() => expect(document.activeElement).toBe(ta));
  return { host, ta };
}

const typeOf = () => sharedNodeStore.getNode(A)?.nodeType;

describe('a row keeps its textarea across a type change (browser mode)', () => {
  let host: HTMLElement | undefined;

  beforeAll(async () => {
    // A row renders the plain fallback until its node component has loaded, and that swap
    // remounts the row. Load the components first so the row starts settled.
    await Promise.all(
      ['text', 'checkbox', 'header', 'task'].map((type) => pluginRegistry.getNodeComponent(type))
    );
  });

  beforeEach(() => {
    sharedNodeStore.clearAll();
    structureTree.clear();
    focusManager.clearEditing();
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('offline')));
    // The backend saves what it is sent, so the store keeps what the test typed.
    mockInvoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
      if (command !== 'update_node') return null;
      const stored = sharedNodeStore.getNode(args.id as string);
      return { node: { ...stored, ...(args.update as object), version: (args.version as number) + 1 } };
    });
  });

  afterEach(() => {
    cleanup();
    host?.remove();
    host = undefined;
    focusManager.clearEditing();
    structureTree.clear();
    sharedNodeStore.clearAll();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('typing a heading marker keeps the same textarea and its native undo history', async () => {
    const row = await mountRow('');
    host = row.host;

    await userEvent.keyboard('# ');

    await waitFor(() => expect(typeOf()).toBe('header'));
    await waitFor(() => expect(host?.querySelector('.header-node-wrapper')).toBeTruthy());
    expect(textareaFor(host, A)).toBe(row.ta);
    expect(row.ta.isConnected).toBe(true);
    expect(document.activeElement).toBe(row.ta);
    expect(row.ta.value).toBe('# ');
    expect(row.ta.selectionStart).toBe(2);

    // The typed text is still on the element's own undo stack.
    document.execCommand('undo');
    expect(row.ta.value).not.toBe('# ');
  });

  it('typing a checkbox marker keeps the same textarea and its native undo history', async () => {
    const row = await mountRow('');
    host = row.host;

    await userEvent.keyboard('- [[ ] ');

    await waitFor(() => expect(typeOf()).toBe('checkbox'));
    await waitFor(() => expect(host?.querySelector('.checkbox-node-wrapper')).toBeTruthy());
    expect(textareaFor(host, A)).toBe(row.ta);
    expect(row.ta.isConnected).toBe(true);
    expect(document.activeElement).toBe(row.ta);

    document.execCommand('undo');
    expect(row.ta.value).not.toBe('- [ ] ');
  });

  it('an IME composition survives a type change made while it is in progress', async () => {
    const row = await mountRow('');
    host = row.host;
    const events: string[] = [];
    for (const name of ['compositionstart', 'compositionupdate', 'compositionend']) {
      row.ta.addEventListener(name, () => events.push(name));
    }

    if (server.browser === 'chromium') {
      await cdp().send('Input.imeSetComposition', {
        text: 'に',
        selectionStart: 1,
        selectionEnd: 1
      });
    } else {
      // No input method can be driven in WebKit: dispatch the composition as events.
      row.ta.dispatchEvent(new window.CompositionEvent('compositionstart', { bubbles: true }));
      row.ta.value = 'に';
      row.ta.dispatchEvent(new window.CompositionEvent('compositionupdate', { bubbles: true, data: 'に' }));
    }
    expect(events).toContain('compositionstart');

    // The type changes while the composition is open (a slash command or the type menu
    // would do the same): the textarea must not be replaced.
    sharedNodeStore.updateNode(
      A,
      { nodeType: 'header' },
      { type: 'viewer', viewerId: 'test-change' },
      { skipPersistence: true }
    );
    await waitFor(() => expect(host?.querySelector('.header-node-wrapper')).toBeTruthy());
    expect(textareaFor(host, A)).toBe(row.ta);
    expect(row.ta.isConnected).toBe(true);

    if (server.browser === 'chromium') {
      await cdp().send('Input.insertText', { text: '日本' });
    } else {
      row.ta.value = '日本';
      row.ta.dispatchEvent(new window.CompositionEvent('compositionend', { bubbles: true, data: '日本' }));
    }

    expect(events.filter((name) => name === 'compositionend')).toHaveLength(1);
    expect(textareaFor(host, A)).toBe(row.ta);
    expect(row.ta.value).toContain('日本');
  });
});
