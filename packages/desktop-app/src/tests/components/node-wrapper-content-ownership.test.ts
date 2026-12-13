/**
 * A node wrapper does not keep its own copy of its node's content: it reads the node from
 * the store by id. An edit leaves the wrapper through onContentChanged, and the displayed
 * content changes only when the store's node changes.
 */

import { describe, it, expect, afterEach } from 'vitest';
import { render } from '@testing-library/svelte';
import { tick } from 'svelte';
import HeaderNode from '../../lib/design/components/node-surface.svelte';
import { focusManager } from '../../lib/services/focus-manager.svelte';
import { DEFAULT_PANE_ID } from '../../lib/stores/navigation.svelte';
import { changeStoredNode, seedStoredNode } from '../helpers/test-helpers';

describe('header node content ownership', () => {
  afterEach(() => {
    focusManager.clearEditing();
    document.body.innerHTML = '';
  });

  it('reports an edit through the callback and keeps the stored content until the store changes it', async () => {
    const nodeId = 'header-ownership-node';
    focusManager.focusNode(nodeId, DEFAULT_PANE_ID);
    const events: string[] = [];
    seedStoredNode(nodeId, '# Title', 'header');
    const { container } = render(HeaderNode, {
      props: {
        nodeId,
        onContentChanged: (detail: { content: string }) => events.push(detail.content)
      }
    });
    await tick();

    const textarea = document.getElementById(
      `textarea__${DEFAULT_PANE_ID}__${nodeId}`
    ) as HTMLTextAreaElement;
    expect(textarea).not.toBeNull();
    textarea.value = '## Title\nmore';
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
    await tick();

    expect(events).toContain('## Title more');
    // Still the level of the stored content: no local override.
    expect(container.querySelector('.header-node-wrapper')?.classList.contains('header-h1')).toBe(true);

    changeStoredNode(nodeId, { content: '## Title more' });
    await tick();
    expect(container.querySelector('.header-node-wrapper')?.classList.contains('header-h2')).toBe(true);
  });
});
