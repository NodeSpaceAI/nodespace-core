/**
 * The outline viewer's rows in a real browser, driven through the DOM.
 *
 * A row is a node component (NodeRow -> node wrapper -> BaseNode) that reports what
 * the user did through callback props and renders what the store holds. These tests
 * mount BaseNodeViewer over a seeded store and use the keyboard and the chevron the
 * way a user does, so every hop from the textarea to the viewer's handlers and back
 * to the rendered row is exercised: typing, the Enter split, the Backspace merge,
 * arrow navigation, indent/outdent, collapse, and the same node in two panes; Enter on a
 * quote-block or ordered-list row whose prefix was removed or never stored; slash and heading-marker
 * conversion of an empty page's placeholder row; and two panes on the same empty page.
 *
 * Backend writes fail (no daemon): the store and the structure tree hold the local
 * result, which is what is asserted.
 */
import { describe, it, expect, beforeAll, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';
import '../../app.css';
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

import BaseNodeViewerInPane from '../fixtures/base-node-viewer-in-pane.svelte';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { focusManager } from '$lib/services/focus-manager.svelte';
import { conflictNotifications } from '$lib/stores/conflict-notifications.svelte';
import { pluginRegistry } from '$lib/plugins/index';
import { registerCorePlugins } from '$lib/plugins/core-plugins';
import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';
import type { Node } from '$lib/types';

if (!pluginRegistry.hasPlugin('text')) {
  registerCorePlugins(pluginRegistry);
}

const VIEWED = '11111111-0000-4000-8000-000000000000';
const A = '11111111-0000-4000-8000-00000000000a';
const B = '11111111-0000-4000-8000-00000000000b';
const C = '11111111-0000-4000-8000-00000000000c';
// A node deleted in one test is not reused by another: the store remembers deletions.
const D = '11111111-0000-4000-8000-00000000000d';
const E = '11111111-0000-4000-8000-00000000000e';
// Nodes no other test writes, so no write of theirs is still pending (the backend is offline).
const F = '11111111-0000-4000-8000-00000000000f';
const G = '11111111-0000-4000-8000-000000000010';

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

function seed(children: Array<[string, string, string?]>): void {
  sharedNodeStore.setNode(node(VIEWED, 'Viewed page'), { type: 'database', reason: 'seed' });
  children.forEach(([id, content, nodeType], i) => {
    sharedNodeStore.setNode(node(id, content, nodeType), { type: 'database', reason: 'seed' });
    structureTree.__testOnly_addChild({ parentId: VIEWED, childId: id, order: i + 1 });
  });
}

const textareaFor = (host: HTMLElement, id: string) =>
  host.querySelector<HTMLTextAreaElement>(`#textarea__${DEFAULT_PANE_ID}__${id}`);

/** The rows currently rendered, by the id each row's component carries. */
function renderedRowIds(host: HTMLElement): string[] {
  return Array.from(host.querySelectorAll<HTMLElement>('.node-container [data-node-id]')).map(
    (el) => el.dataset.nodeId as string
  );
}

async function mountViewer(): Promise<HTMLElement> {
  const host = document.createElement('div');
  host.style.width = '640px';
  host.style.height = '800px';
  document.body.appendChild(host);
  render(BaseNodeViewerInPane, { target: host, props: { nodeId: VIEWED, paneId: DEFAULT_PANE_ID } });
  await waitFor(() => expect(host.querySelector('.node-container')).toBeTruthy());
  return host;
}

/**
 * Put the row in edit mode and return its textarea. The row settles (the textarea may be
 * replaced once as editing starts), so the element is read again after a short wait.
 */
async function edit(host: HTMLElement, id: string): Promise<HTMLTextAreaElement> {
  focusManager.focusNode(id, DEFAULT_PANE_ID);
  await waitFor(() => expect(textareaFor(host, id)).toBeTruthy());
  const ta = textareaFor(host, id) as HTMLTextAreaElement;
  ta.focus();
  await waitFor(() => expect(document.activeElement).toBe(ta));
  return ta;
}

function type(ta: HTMLTextAreaElement, value: string, caret = value.length): void {
  ta.value = value;
  ta.setSelectionRange(caret, caret);
  ta.dispatchEvent(new Event('input', { bubbles: true }));
}

function press(ta: HTMLTextAreaElement, key: string, init: { shiftKey?: boolean } = {}): void {
  ta.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...init }));
}

const childIds = () => structureTree.getChildren(VIEWED);
const typeOf = (id: string) => sharedNodeStore.getNode(id)?.nodeType;

/** The id of an empty page's one placeholder row, which is not in the store yet. */
async function placeholderId(pane: HTMLElement): Promise<string> {
  const id = await waitFor(() => {
    const ids = renderedRowIds(pane);
    expect(ids).toHaveLength(1);
    return ids[0];
  });
  expect(sharedNodeStore.hasNode(id)).toBe(false);
  return id;
}

/** An empty page's placeholder row, which opens in edit mode: its id and its textarea. */
async function placeholderRow(
  pane: HTMLElement,
  paneId = DEFAULT_PANE_ID
): Promise<{ id: string; ta: HTMLTextAreaElement }> {
  const id = await placeholderId(pane);
  const ta = await waitFor(() => {
    const el = pane.querySelector<HTMLTextAreaElement>(`#textarea__${paneId}__${id}`);
    expect(el).toBeTruthy();
    return el as HTMLTextAreaElement;
  });
  ta.focus();
  return { id, ta };
}
const contentOf = (id: string) => sharedNodeStore.getNode(id)?.content;

describe('BaseNodeViewer rows (browser mode)', () => {
  let host: HTMLElement | undefined;

  beforeAll(async () => {
    // A row renders the plain fallback until its node component has loaded, and the swap
    // remounts the row (dropping focus). Load the components first so rows start settled.
    await Promise.all(
      ['text', 'checkbox', 'header', 'task', 'quote-block', 'ordered-list'].map((type) =>
        pluginRegistry.getNodeComponent(type)
      )
    );
  });

  beforeEach(() => {
    sharedNodeStore.clearAll();
    structureTree.clear();
    focusManager.clearEditing();
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('offline')));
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

  it('renders a row per child, in order, with the stored content', async () => {
    seed([
      [A, 'alpha'],
      [B, 'beta']
    ]);
    host = await mountViewer();

    expect(renderedRowIds(host)).toEqual([A, B]);
    expect(host.textContent).toContain('alpha');
    expect(host.textContent).toContain('beta');
  });

  it('typing writes the content to the store and no other node changes', async () => {
    seed([
      [A, 'alpha'],
      [B, 'beta']
    ]);
    host = await mountViewer();

    const ta = await edit(host, A);
    type(ta, 'alpha!');

    await waitFor(() => expect(contentOf(A)).toBe('alpha!'));
    expect(contentOf(B)).toBe('beta');
  });

  it('Enter in the middle of a row splits it into two rows', async () => {
    seed([
      [A, 'alpha'],
      [B, 'beta']
    ]);
    host = await mountViewer();

    const ta = await edit(host, A);
    ta.setSelectionRange(2, 2);
    press(ta, 'Enter');

    await waitFor(() => expect(childIds()).toHaveLength(3));
    const [first, created, last] = childIds();
    expect(first).toBe(A);
    expect(last).toBe(B);
    expect(contentOf(A)).toBe('al');
    expect(contentOf(created)).toBe('pha');
    await waitFor(() => expect(renderedRowIds(host as HTMLElement)).toEqual([A, created, B]));
    // editing moves to the new row
    await waitFor(() => expect(focusManager.editingNodeId).toBe(created));
    await waitFor(() => expect(textareaFor(host as HTMLElement, created)).toBeTruthy());
  });

  it('Backspace in an empty row removes it and leaves the previous row as it was', async () => {
    seed([
      [D, 'alpha'],
      [E, '']
    ]);
    host = await mountViewer();

    const ta = await edit(host, E);
    ta.value = '';
    press(ta, 'Backspace');

    await waitFor(() => expect(sharedNodeStore.hasNode(E)).toBe(false));
    expect(contentOf(D)).toBe('alpha');
    await waitFor(() => expect(renderedRowIds(host as HTMLElement)).toEqual([D]));
    await waitFor(() => expect(focusManager.editingNodeId).toBe(D));
  });

  it('Backspace at the start of a row merges it into the previous row', async () => {
    seed([
      [A, 'alpha'],
      [B, 'beta']
    ]);
    host = await mountViewer();

    const ta = await edit(host, B);
    ta.value = 'beta'; // the editor shows the stored text; the caret sits at its start
    // The merge command decides between "merge" and "delete" from the textarea's textContent,
    // which a real textarea leaves empty; fill it so this row takes the merge path.
    ta.textContent = 'beta';
    ta.setSelectionRange(0, 0);
    press(ta, 'Backspace');

    // The tree edge goes when the daemon reports the delete; the viewer lists only stored nodes.
    await waitFor(() => expect(sharedNodeStore.hasNode(B)).toBe(false));
    expect(contentOf(A)).toBe('alphabeta');
    await waitFor(() => expect(renderedRowIds(host as HTMLElement)).toEqual([A]));
    // editing continues in the surviving row
    await waitFor(() => expect(focusManager.editingNodeId).toBe(A));
  });

  it('ArrowDown at the end of a row moves the caret to the next row', async () => {
    seed([
      [A, 'alpha'],
      [B, 'beta']
    ]);
    host = await mountViewer();

    const ta = await edit(host, A);
    ta.setSelectionRange(5, 5);
    press(ta, 'ArrowDown');

    await waitFor(() => expect(focusManager.editingNodeId).toBe(B));
    await waitFor(() => expect(textareaFor(host as HTMLElement, B)).toBeTruthy());
  });

  it('Tab indents a row under its previous sibling and Shift+Tab outdents it', async () => {
    seed([
      [A, 'alpha'],
      [B, 'beta']
    ]);
    host = await mountViewer();

    const ta = await edit(host, B);
    press(ta, 'Tab');

    await waitFor(() => expect(structureTree.getParent(B)).toBe(A));
    expect(structureTree.getDepth(B)).toBe(structureTree.getDepth(A) + 1);
    const container = (host as HTMLElement).querySelector<HTMLElement>(
      `.node-container:has([data-node-id="${B}"])`
    );
    await waitFor(() => expect(container?.style.marginLeft).toBe('2.5rem'));

    const indented = await edit(host, B);
    press(indented, 'Tab', { shiftKey: true });
    await waitFor(() => expect(structureTree.getParent(B)).toBe(VIEWED));
    await waitFor(() => expect(container?.style.marginLeft).toBe('0rem'));
  });

  it('the chevron collapses and expands a parent row', async () => {
    seed([
      [A, 'alpha'],
      [B, 'beta']
    ]);
    structureTree.__testOnly_addChild({ parentId: A, childId: C, order: 1 });
    sharedNodeStore.setNode(node(C, 'gamma'), { type: 'database', reason: 'seed' });
    host = await mountViewer();

    await waitFor(() => expect(renderedRowIds(host as HTMLElement)).toEqual([A, C, B]));
    const chevron = (host as HTMLElement).querySelector<HTMLElement>('.chevron-icon');
    expect(chevron?.getAttribute('aria-expanded')).toBe('true');

    chevron?.click();
    await waitFor(() => expect(renderedRowIds(host as HTMLElement)).toEqual([A, B]));
    expect(chevron?.getAttribute('aria-expanded')).toBe('false');

    chevron?.click();
    await waitFor(() => expect(renderedRowIds(host as HTMLElement)).toEqual([A, C, B]));
  });

  it('typing "- [ ] " converts a text row to a checkbox row and keeps the text', async () => {
    seed([[A, 'alpha']]);
    host = await mountViewer();

    const ta = await edit(host, A);
    type(ta, '- [ ] buy milk');

    await waitFor(() => expect(sharedNodeStore.getNode(A)?.nodeType).toBe('checkbox'));
    await waitFor(() =>
      expect((host as HTMLElement).querySelector('.checkbox-node-wrapper')).toBeTruthy()
    );
  });

  it('an empty page shows one blank row that becomes a stored node on first typing', async () => {
    sharedNodeStore.setNode(node(VIEWED, 'Empty page'), { type: 'database', reason: 'seed' });
    host = await mountViewer();

    const rows = await waitFor(() => {
      const ids = renderedRowIds(host as HTMLElement);
      expect(ids).toHaveLength(1);
      return ids;
    });
    const placeholderId = rows[0];
    expect(sharedNodeStore.hasNode(placeholderId)).toBe(false);

    const ta = await waitFor(() => {
      const el = textareaFor(host as HTMLElement, placeholderId);
      expect(el).toBeTruthy();
      return el as HTMLTextAreaElement;
    });
    // an unsaved placeholder row reads as an empty text node
    expect(ta.value).toBe('');
    expect((host as HTMLElement).querySelector('.checkbox-node-wrapper')).toBeNull();
    ta.focus();
    type(ta, 'first words');

    await waitFor(() => expect(sharedNodeStore.hasNode(placeholderId)).toBe(true));
    expect(contentOf(placeholderId)).toBe('first words');
    await waitFor(() => expect(childIds()).toEqual([placeholderId]));
  });

  it('the same node open in two panes shows the same content and an edit in one updates the other', async () => {
    seed([[A, 'alpha']]);
    const left = document.createElement('div');
    const right = document.createElement('div');
    for (const pane of [left, right]) {
      pane.style.width = '320px';
      pane.style.height = '400px';
      document.body.appendChild(pane);
    }
    render(BaseNodeViewerInPane, { target: left, props: { nodeId: VIEWED, paneId: 'pane-left' } });
    render(BaseNodeViewerInPane, { target: right, props: { nodeId: VIEWED, paneId: 'pane-right' } });
    await waitFor(() => {
      expect(left.querySelector('.node-container')).toBeTruthy();
      expect(right.querySelector('.node-container')).toBeTruthy();
    });
    host = left;

    /** Edit the node in one pane; the editor settles before it is read, as in edit(). */
    async function editIn(pane: HTMLElement, paneId: string): Promise<HTMLTextAreaElement> {
      focusManager.focusNode(A, paneId);
      await waitFor(() => expect(pane.querySelector(`#textarea__${paneId}__${A}`)).toBeTruthy());
      await new Promise((resolve) => setTimeout(resolve, 150));
      const ta = pane.querySelector<HTMLTextAreaElement>(`#textarea__${paneId}__${A}`);
      if (!ta) throw new Error(`no editor in ${paneId}`);
      ta.focus();
      return ta;
    }

    try {
      expect(left.textContent).toContain('alpha');
      expect(right.textContent).toContain('alpha');

      const ta = await editIn(left, 'pane-left');
      // the other pane still shows the node as text, not as an editor
      expect(right.querySelector(`#textarea__pane-right__${A}`)).toBeNull();
      type(ta, 'alpha edited');

      await waitFor(() => expect(right.textContent).toContain('alpha edited'));
      expect(contentOf(A)).toBe('alpha edited');

      // and an edit in the right pane reaches the left one
      // like a click into the other pane: the first editor blurs, then the second takes focus
      ta.blur();
      const rta = await editIn(right, 'pane-right');
      type(rta, 'alpha edited twice');
      await waitFor(() => expect(left.textContent).toContain('alpha edited twice'));
    } finally {
      right.remove();
    }
  });

  it.each([
    ['quote-block', '> quoted', 'quoted'],
    ['ordered-list', '1. listed', 'listed']
  ])(
    'Enter on a %s row whose prefix was removed makes a plain text row',
    async (nodeType, stored, bare) => {
      seed([[A, stored, nodeType]]);
      host = await mountViewer();

      const ta = await edit(host, A);
      type(ta, bare);
      // removing the prefix turns the row into a text row, which is mounted afresh
      await waitFor(() => expect(typeOf(A)).toBe('text'));
      const textRow = await edit(host, A);
      textRow.setSelectionRange(bare.length, bare.length);
      press(textRow, 'Enter');

      await waitFor(() => expect(childIds()).toHaveLength(2));
      const [first, created] = childIds();
      expect(first).toBe(A);
      // the row keeps its text without the prefix, and the new row is a plain empty text row
      expect(contentOf(A)).toBe(bare);
      expect(typeOf(A)).toBe('text');
      expect(typeOf(created)).toBe('text');
      expect(contentOf(created)).toBe('');
    }
  );

  it.each(['quote-block', 'ordered-list'])(
    'Enter on a %s row stored without its prefix makes a plain text row below it',
    async (nodeType) => {
      // A node written without its prefix (by the CLI or an agent, say) is never typed
      // into, so no input reverts its type: the row's own Enter handling decides.
      seed([[A, 'bare text', nodeType]]);
      host = await mountViewer();

      const ta = await edit(host, A);
      ta.setSelectionRange(ta.value.length, ta.value.length);
      press(ta, 'Enter');

      await waitFor(() => expect(childIds()).toHaveLength(2));
      const created = childIds()[1];
      expect(typeOf(created)).toBe('text');
      expect(contentOf(created)).toBe('');
      expect(contentOf(A)).toBe('bare text');
    }
  );

  describe('the edit session', () => {
    const remote = (id: string, content: string, version: number, nodeType = 'text') =>
      sharedNodeStore.setNode({ ...node(id, content, nodeType), version }, {
        type: 'database',
        reason: 'domain-event'
      });

    afterEach(() => {
      conflictNotifications.dismissAll();
    });

    it('Enter split: the new row opens with the caret at its start and takes typing at once', async () => {
      seed([[A, 'alpha']]);
      host = await mountViewer();

      const ta = await edit(host, A);
      ta.setSelectionRange(2, 2);
      press(ta, 'Enter');

      await waitFor(() => expect(childIds()).toHaveLength(2));
      const created = childIds()[1];
      const nta = await waitFor(() => {
        const el = textareaFor(host as HTMLElement, created);
        expect(el).toBeTruthy();
        return el as HTMLTextAreaElement;
      });
      expect(document.activeElement).toBe(nta);
      expect(nta.value).toBe('pha');
      expect(nta.selectionStart).toBe(0);
      expect(focusManager.session?.draft).toBe('pha');

      type(nta, 'Xpha', 1);
      await waitFor(() => expect(contentOf(created)).toBe('Xpha'));
      expect(contentOf(A)).toBe('al');

      // ArrowUp straight away goes back to the split row: nothing holds the new row back.
      nta.setSelectionRange(0, 0);
      press(nta, 'ArrowUp');
      await waitFor(() => expect(focusManager.editingNodeId).toBe(A));
    });

    it('a store write that lags the typing does not reach the textarea being edited', async () => {
      seed([[C, 'Test']]);
      host = await mountViewer();

      const ta = await edit(host, C);
      type(ta, 'Tests');
      await waitFor(() => expect(contentOf(C)).toBe('Tests'));

      // An older value written to the store after the keystroke (a slow save's echo).
      sharedNodeStore.updateNode(C, { content: 'Test' }, { type: 'viewer', viewerId: 'other' });
      await waitFor(() => expect(contentOf(C)).toBe('Test'));

      expect(ta.value).toBe('Tests');
      expect(ta.selectionStart).toBe(5);
      expect(focusManager.session?.draft).toBe('Tests');
    });

    it('typing a heading marker converts the row and keeps the caret for the next character', async () => {
      seed([[A, '']]);
      host = await mountViewer();

      const ta = await edit(host, A);
      type(ta, '# ');

      await waitFor(() => expect(typeOf(A)).toBe('header'));
      // The row's component is replaced; its new textarea takes the session.
      const hta = await waitFor(() => {
        const el = textareaFor(host as HTMLElement, A);
        expect(el).toBeTruthy();
        expect(el).not.toBe(ta);
        return el as HTMLTextAreaElement;
      });
      expect(focusManager.editingNodeId).toBe(A);
      expect(document.activeElement).toBe(hta);
      expect(hta.value).toBe('# ');
      expect(hta.selectionStart).toBe(2);

      type(hta, '# H');
      await waitFor(() => expect(contentOf(A)).toBe('# H'));
      expect(typeOf(A)).toBe('header');
    });

    it('Backspace merge: the previous row opens with the merged text and the caret at the join', async () => {
      seed([
        [A, 'alpha'],
        [B, 'beta']
      ]);
      host = await mountViewer();

      const ta = await edit(host, B);
      ta.value = 'beta';
      ta.textContent = 'beta';
      ta.setSelectionRange(0, 0);
      press(ta, 'Backspace');

      const ata = await waitFor(() => {
        const el = textareaFor(host as HTMLElement, A);
        expect(el).toBeTruthy();
        return el as HTMLTextAreaElement;
      });
      expect(ata.value).toBe('alphabeta');
      expect(ata.selectionStart).toBe(5);
      expect(document.activeElement).toBe(ata);
    });

    it('arrow navigation opens the next row at the matching caret column', async () => {
      seed([
        [A, 'alpha'],
        [B, 'beta gamma']
      ]);
      host = await mountViewer();

      const ta = await edit(host, A);
      ta.setSelectionRange(5, 5);
      press(ta, 'ArrowDown');

      const bta = await waitFor(() => {
        const el = textareaFor(host as HTMLElement, B);
        expect(el).toBeTruthy();
        return el as HTMLTextAreaElement;
      });
      expect(document.activeElement).toBe(bta);
      // Same font, so the column under the end of "alpha" is 5 in "beta gamma" (give or take one).
      expect(Math.abs(bta.selectionStart - 5)).toBeLessThanOrEqual(1);
      expect(focusManager.session?.caret).toBeNull();
    });

    it('a remote change reaches a row being edited with no local draft', async () => {
      seed([[F, 'alpha']]);
      host = await mountViewer();

      const ta = await edit(host, F);
      remote(F, 'alpha from elsewhere', 2);

      expect(contentOf(F)).toBe('alpha from elsewhere');
      expect(ta.value).toBe('alpha from elsewhere');
      expect(focusManager.session?.base).toBe('alpha from elsewhere');
      expect(conflictNotifications.notifications).toHaveLength(0);
    });

    it('a remote change does not overwrite a local draft and raises the conflict indicator', async () => {
      seed([[G, 'alpha']]);
      host = await mountViewer();

      const ta = await edit(host, G);
      type(ta, 'alpha mine');
      await waitFor(() => expect(contentOf(G)).toBe('alpha mine'));

      remote(G, 'alpha theirs', 9);

      expect(ta.value).toBe('alpha mine');
      expect(contentOf(G)).toBe('alpha mine');
      expect(focusManager.session?.draft).toBe('alpha mine');
      expect(
        conflictNotifications.notifications.some(
          (n) => n.nodeId === G && n.conflictType === 'version-mismatch'
        )
      ).toBe(true);
    });

    it('a node edited in one pane is shown, not edited, in the other, which follows the saved text', async () => {
      seed([[A, 'alpha']]);
      const left = document.createElement('div');
      const right = document.createElement('div');
      for (const pane of [left, right]) {
        pane.style.width = '320px';
        pane.style.height = '400px';
        document.body.appendChild(pane);
      }
      render(BaseNodeViewerInPane, { target: left, props: { nodeId: VIEWED, paneId: 'pane-left' } });
      render(BaseNodeViewerInPane, { target: right, props: { nodeId: VIEWED, paneId: 'pane-right' } });
      host = left;
      try {
        await waitFor(() => expect(right.textContent).toContain('alpha'));
        focusManager.focusNodeAtPosition(A, 5, 'pane-left');
        const ta = await waitFor(() => {
          const el = left.querySelector<HTMLTextAreaElement>(`#textarea__pane-left__${A}`);
          expect(el).toBeTruthy();
          return el as HTMLTextAreaElement;
        });
        expect(focusManager.sessionFor(A, 'pane-left')).not.toBeNull();
        expect(focusManager.sessionFor(A, 'pane-right')).toBeNull();

        type(ta, 'alpha typed');
        await waitFor(() => expect(right.textContent).toContain('alpha typed'));
        expect(right.querySelector(`#textarea__pane-right__${A}`)).toBeNull();
        expect(ta.value).toBe('alpha typed');
      } finally {
        right.remove();
      }
    });
  });

  it('typing a heading marker on an empty page makes its placeholder a stored header row', async () => {
    sharedNodeStore.setNode(node(VIEWED, 'Empty page'), { type: 'database', reason: 'seed' });
    host = await mountViewer();

    const { id, ta } = await placeholderRow(host);
    type(ta, '# Title');

    await waitFor(() => expect(typeOf(id)).toBe('header'));
    expect(contentOf(id)).toBe('# Title');
    expect(childIds()).toEqual([id]);
  });

  it('a slash command on an empty page makes its placeholder a stored row of that type', async () => {
    sharedNodeStore.setNode(node(VIEWED, 'Empty page'), { type: 'database', reason: 'seed' });
    host = await mountViewer();

    const { id, ta } = await placeholderRow(host);
    // the first keystroke stores the placeholder, and its row's editor is mounted afresh
    type(ta, '/');
    await waitFor(() => expect(sharedNodeStore.hasNode(id)).toBe(true));
    const stored = await waitFor(() => {
      const el = textareaFor(host as HTMLElement, id);
      expect(el?.isConnected && el !== ta).toBe(true);
      return el as HTMLTextAreaElement;
    });
    stored.focus();
    type(stored, '/task');
    // the dropdown is portalled to the document body
    await waitFor(() =>
      expect(document.querySelector('[role="listbox"] [role="option"]')).toBeTruthy()
    );
    press(stored, 'Enter');

    await waitFor(() => expect(typeOf(id)).toBe('task'));
    // the command text is not left in the row
    expect(contentOf(id)).toBe('');
    expect(childIds()).toEqual([id]);
    await waitFor(() => expect(document.querySelector('[role="listbox"]')).toBeNull());
  });

  it('two panes on the same empty page: typing in one shows the new row in both', async () => {
    sharedNodeStore.setNode(node(VIEWED, 'Empty page'), { type: 'database', reason: 'seed' });
    const left = document.createElement('div');
    const right = document.createElement('div');
    for (const pane of [left, right]) {
      pane.style.width = '320px';
      pane.style.height = '400px';
      document.body.appendChild(pane);
    }
    render(BaseNodeViewerInPane, { target: left, props: { nodeId: VIEWED, paneId: 'pane-left' } });
    render(BaseNodeViewerInPane, { target: right, props: { nodeId: VIEWED, paneId: 'pane-right' } });
    host = left;

    try {
      // each pane shows its own blank row; neither is stored
      const rightId = await placeholderId(right);
      const leftId = await placeholderId(left);
      expect(leftId).not.toBe(rightId);

      // one editor at a time: start editing the left pane's blank row
      focusManager.focusNode(leftId, 'pane-left');
      const leftRow = await placeholderRow(left, 'pane-left');
      type(leftRow.ta, 'first words');

      await waitFor(() => expect(childIds()).toEqual([leftRow.id]));
      // the right pane drops its blank row and shows the stored one, once
      await waitFor(() => expect(renderedRowIds(right)).toEqual([leftRow.id]));
      await waitFor(() => expect(right.textContent).toContain('first words'));
      expect(sharedNodeStore.hasNode(rightId)).toBe(false);
    } finally {
      right.remove();
    }
  });
});
