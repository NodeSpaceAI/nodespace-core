/**
 * An ordered list's item that wraps onto further lines starts each of them at the
 * column of the first line's text, never under the number, in a real browser because
 * wrapping needs real layout. The row is the real node component (BaseNodeViewer ->
 * OrderedListNode -> BaseNode) over a seeded store.
 */
import { describe, it, expect, beforeAll, afterEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';
import '../../app.css';
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

import BaseNodeViewerInPane from '../fixtures/base-node-viewer-in-pane.svelte';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { extractRenderedText } from '$lib/utils/rendered-text-offset';
import { pluginRegistry } from '$lib/plugins/index';
import { registerCorePlugins } from '$lib/plugins/core-plugins';
import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';
import type { Node } from '$lib/types';

const VIEWED = '22222222-0000-4000-8000-000000000000';
const LIST = '22222222-0000-4000-8000-00000000000a';

const LONG =
  'an item long enough to wrap onto several lines at this narrow width, so each of its ' +
  'further lines can be measured against the first';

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

async function mountList(content: string): Promise<HTMLElement> {
  sharedNodeStore.setNode(node(VIEWED, 'Viewed page'), { type: 'database', reason: 'seed' });
  sharedNodeStore.setNode(node(LIST, content, 'ordered-list'), { type: 'database', reason: 'seed' });
  structureTree.__testOnly_addChild({ parentId: VIEWED, childId: LIST, order: 1 });
  const host = document.createElement('div');
  host.style.width = '320px';
  document.body.appendChild(host);
  render(BaseNodeViewerInPane, { target: host, props: { nodeId: VIEWED, paneId: DEFAULT_PANE_ID } });
  // The row is plain BaseNode until the ordered-list component has loaded
  await waitFor(() =>
    expect(
      host.querySelector(`.ordered-list-node-wrapper #view__${DEFAULT_PANE_ID}__${LIST}`)
    ).toBeTruthy()
  );
  return host;
}

type Row = { top: number; text: string; lefts: number[] };

/**
 * The visual rows of an element's text, from each character's own client rect: for
 * each row the text on it and each character's left edge.
 */
function visualRows(element: HTMLElement): Row[] {
  const rows: Row[] = [];
  const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
  for (let text = walker.nextNode(); text; text = walker.nextNode()) {
    for (let i = 0; i < (text.textContent ?? '').length; i++) {
      const char = text.textContent![i];
      if (char === '\n') continue;
      const range = document.createRange();
      range.setStart(text, i);
      range.setEnd(text, i + 1);
      const rect = range.getClientRects()[0];
      if (!rect) continue;
      const row = rows.find((r) => Math.abs(r.top - rect.top) < rect.height / 2);
      if (row) {
        row.text += char;
        row.lefts.push(rect.left);
      } else {
        rows.push({ top: rect.top, text: char, lefts: [rect.left] });
      }
    }
  }
  return rows.sort((a, b) => a.top - b.top);
}

/** The left edge of a row's first character after its leading number mark, if any. */
function textStart(row: Row): number {
  const mark = /^\d+\. /.exec(row.text);
  return Math.min(...row.lefts.slice(mark ? mark[0].length : 0));
}

describe('Ordered list hanging indent (Browser Mode)', () => {
  beforeAll(() => {
    if (!pluginRegistry.hasPlugin('text')) registerCorePlugins(pluginRegistry);
  });

  afterEach(() => {
    cleanup();
    document.body.innerHTML = '';
  });

  it('starts every wrapped line of an item at its text, never under the number', async () => {
    const host = await mountList(`1. first ${LONG}\n1. second ${LONG}`);
    const view = host.querySelector<HTMLElement>(`#view__${DEFAULT_PANE_ID}__${LIST}`)!;
    const rows = visualRows(view);

    const firsts = rows.filter((row) => /^\d+\. /.test(row.text));
    expect(firsts.map((row) => row.text.slice(0, 3))).toEqual(['1. ', '2. ']);
    const column = textStart(firsts[0]);
    expect(textStart(firsts[1])).toBeCloseTo(column, 0);
    // the numbers stand left of the text
    expect(Math.min(...firsts[0].lefts)).toBeLessThan(column - 4);

    const wrapped = rows.filter((row) => !/^\d+\. /.test(row.text));
    expect(wrapped.length).toBeGreaterThanOrEqual(4);
    for (const row of wrapped) {
      expect(Math.min(...row.lefts)).toBeCloseTo(column, 0);
    }
  });

  it('starts the text of items 1 to 10 at one column, wrapped lines too', async () => {
    const host = await mountList(Array.from({ length: 10 }, () => `1. ${LONG}`).join('\n'));
    const view = host.querySelector<HTMLElement>(`#view__${DEFAULT_PANE_ID}__${LIST}`)!;
    const rows = visualRows(view);

    const firsts = rows.filter((row) => /^\d+\. /.test(row.text));
    expect(firsts.map((row) => /^\d+\. /.exec(row.text)![0])).toEqual(
      Array.from({ length: 10 }, (_, i) => `${i + 1}. `)
    );
    const column = textStart(firsts[9]);
    for (const row of firsts) {
      expect(textStart(row)).toBeCloseTo(column, 0);
    }
    const wrapped = rows.filter((row) => !/^\d+\. /.test(row.text));
    expect(wrapped.length).toBeGreaterThanOrEqual(20);
    for (const row of wrapped) {
      expect(Math.min(...row.lefts)).toBeCloseTo(column, 0);
    }
  });

  it('renders the same text as the lines it shows, so offsets read from it hold', async () => {
    const content = `1. first **bold** ${LONG}\n1. second\n1. `;
    const host = await mountList(content);
    const view = host.querySelector<HTMLElement>(`#view__${DEFAULT_PANE_ID}__${LIST}`)!;
    expect(extractRenderedText(view)).toBe(`1. first bold ${LONG}\n2. second\n3. `);
  });

  it('copies each item as one line, its number and text together', async () => {
    const host = await mountList(`1. first ${LONG}\n1. second`);
    const view = host.querySelector<HTMLElement>(`#view__${DEFAULT_PANE_ID}__${LIST}`)!;
    const selection = window.getSelection()!;
    selection.selectAllChildren(view);
    // A selection reads as the browser copies it as plain text
    expect(selection.toString().trim()).toBe(`1. first ${LONG}\n2. second`);
    selection.removeAllRanges();
  });
});
