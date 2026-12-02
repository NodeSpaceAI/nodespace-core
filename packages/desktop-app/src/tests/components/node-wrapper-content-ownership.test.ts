/**
 * A node wrapper does not keep its own copy of the content it was given: an edit
 * leaves the wrapper through onContentChanged, and the displayed content changes
 * only when the parent passes the new value back.
 */

import { describe, it, expect, afterEach } from 'vitest';
import { render } from '@testing-library/svelte';
import { tick } from 'svelte';
import HeaderNode from '../../lib/design/components/header-node.svelte';
import { focusManager } from '../../lib/services/focus-manager.svelte';
import { DEFAULT_PANE_ID } from '../../lib/stores/navigation.svelte';

describe('header node content ownership', () => {
  afterEach(() => {
    focusManager.clearEditing();
    document.body.innerHTML = '';
  });

  it('reports an edit through the callback and keeps the passed content until the parent changes it', async () => {
    const nodeId = 'header-ownership-node';
    focusManager.focusNode(nodeId, DEFAULT_PANE_ID);
    const events: string[] = [];
    const { container, rerender } = render(HeaderNode, {
      props: {
        nodeId,
        content: '# Title',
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
    // Still the level of the content the parent passed: no local override.
    expect(container.querySelector('.header-node-wrapper')?.classList.contains('header-h1')).toBe(true);

    await rerender({ nodeId, content: '## Title more' });
    await tick();
    expect(container.querySelector('.header-node-wrapper')?.classList.contains('header-h2')).toBe(true);
  });
});
