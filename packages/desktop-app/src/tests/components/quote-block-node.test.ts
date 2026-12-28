/**
 * Quote block in the node surface: its view shows the lines without their "> " prefix,
 * and Enter keeps quoting (the new line starts with "> ") while a line that is no longer a
 * quote turns the node back into text. Mounts the real node surface; only the row editor
 * is a stand-in (it shows the view text and presses Enter).
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent } from '@testing-library/svelte';
import { tick } from 'svelte';

vi.mock('$lib/design/components/base-node.svelte', async () => {
  return await import('../fixtures/fake-base-node-enter.svelte');
});

import NodeSurface from '$lib/design/components/node-surface.svelte';
import { seedStoredNode } from '../helpers/test-helpers';
import type { CreateNewNodeDetail } from '$lib/design/components/node-row-types';

function mount(content: string) {
  seedStoredNode('q1', content, 'quote-block');
  const created: CreateNewNodeDetail[] = [];
  const result = render(NodeSurface, {
    props: { nodeId: 'q1', onCreateNewNode: (d: CreateNewNodeDetail) => created.push(d) }
  });
  return { ...result, created };
}

function viewText(container: HTMLElement): string {
  return (container.querySelector('[data-testid="fake-view"]') as HTMLElement).textContent ?? '';
}

async function pressEnterWith(
  result: ReturnType<typeof mount>,
  typed: string
): Promise<CreateNewNodeDetail> {
  const textarea = result.getByTestId('fake-textarea') as HTMLTextAreaElement;
  await fireEvent.input(textarea, { target: { value: typed } });
  await fireEvent.click(result.getByTestId('press-enter'));
  await tick();
  expect(result.created).toHaveLength(1);
  return result.created[0];
}

describe('quote block view', () => {
  afterEach(() => cleanup());

  it('shows every line without its "> " prefix', () => {
    const { container } = mount('> Line 1\n> Line 2\n> Line 3');
    expect(viewText(container)).toBe('Line 1\nLine 2\nLine 3');
  });

  it('shows a bare ">" line as an empty line', () => {
    const { container } = mount('> Line 1\n> \n> Line 3');
    expect(viewText(container)).toBe('Line 1\n\nLine 3');
  });

  it('strips a ">" that has no space after it', () => {
    const { container } = mount('>Line1\n>Line2');
    expect(viewText(container)).toBe('Line1\nLine2');
  });

  it('keeps an empty line between quoted lines', () => {
    const { container } = mount('> Line 1\n\n> Line 3');
    expect(viewText(container)).toBe('Line 1\n\nLine 3');
  });

  it('strips only the leading prefix, keeping inline markdown and later ">"', () => {
    const { container } = mount('> **Bold** a > b\nplain a > b');
    expect(viewText(container)).toBe('**Bold** a > b\nplain a > b');
  });
});

describe('Enter in a quote block', () => {
  afterEach(() => cleanup());

  it('keeps quoting: the new node is a quote starting with "> " and the caret after it', async () => {
    const result = mount('> Line 1');
    const detail = await pressEnterWith(result, '> Line 1');

    expect(detail.nodeType).toBe('quote-block');
    expect(detail.currentContent).toBe('> Line 1');
    expect(detail.newContent).toBe('> ');
    expect(detail.newNodeCursorPosition).toBe(2);
  });

  it('turns the node back into text when its first line is no longer a quote', async () => {
    const result = mount('> Line 1');
    const detail = await pressEnterWith(result, 'Line 1\n> Line 2');

    expect(detail.nodeType).toBe('text');
    expect(detail.currentContent).toBe('Line 1\nLine 2');
    expect(detail.newContent).toBeUndefined();
  });
});
