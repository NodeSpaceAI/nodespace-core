/**
 * An ordered list keeps the numbers its lines are written with (`1. 2. 3.`), gives a
 * line with no number the next one, and shows its lines numbered by position.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent } from '@testing-library/svelte';
import { tick } from 'svelte';

vi.mock('$lib/design/components/base-node.svelte', async () => {
  return await import('../fixtures/fake-base-node-textarea.svelte');
});

import OrderedListNode from '$lib/design/components/ordered-list-node.svelte';
import {
  insertOrderedListLineBreak,
  numberOrderedListLines,
  orderedListDisplayLines
} from '$lib/types/ordered-list-node';
import { seedStoredNode } from '../helpers/test-helpers';

function mount(content: string) {
  cleanup();
  const changes: string[] = [];
  seedStoredNode('ol1', content, 'ordered-list');
  const { getByTestId } = render(OrderedListNode, {
    props: {
      nodeId: 'ol1',
      onContentChanged: (detail: { content: string }) => changes.push(detail.content)
    }
  });
  const ta = getByTestId('fake-textarea') as HTMLTextAreaElement;
  ta.value = content;
  return { ta, view: getByTestId('fake-view'), changes };
}

async function type(content: string, typed: string) {
  const { ta, changes } = mount(content);
  ta.value = typed;
  await fireEvent.input(ta);
  return changes;
}

describe('OrderedListNode stores the numbers as typed', () => {
  afterEach(() => cleanup());

  it('keeps "2. second" typed on the second line', async () => {
    expect(await type('1. first', '1. first\n2. second')).toEqual(['1. first\n2. second']);
  });

  it('keeps a line that starts with "10."', async () => {
    expect(await type('9. ninth', '9. ninth\n10. tenth')).toEqual(['9. ninth\n10. tenth']);
    expect(await type('1. a', '10.tenth')).toEqual(['10. tenth']);
  });

  it('gives a line with no number the next one', async () => {
    expect(await type('1. a\n2. b', '1. a\n2. b\nc')).toEqual(['1. a\n2. b\n3. c']);
    expect(await type('1. a', '1. a\n')).toEqual(['1. a\n2. ']);
    expect(await type('', 'first')).toEqual(['1. first']);
  });

  it('reads a bare "1" left by deleting its dot as the number 1', async () => {
    expect(await type('1. Item', '1Item')).toEqual(['1. Item']);
    expect(await type('1. Item', '1 Item')).toEqual(['1. Item']);
  });
});

describe('OrderedListNode Shift+Enter continues the count', () => {
  afterEach(() => cleanup());

  it('inserts the next number with the caret after it', async () => {
    const { ta, changes } = mount('1. a\n2. b');
    ta.setSelectionRange(9, 9);
    const notCancelled = await fireEvent.keyDown(ta, { key: 'Enter', shiftKey: true });
    await tick();
    expect(ta.value).toBe('1. a\n2. b\n3. ');
    expect(ta.selectionStart).toBe(13);
    expect(changes).toEqual(['1. a\n2. b\n3. ']);
    expect(notCancelled).toBe(false);
  });

  it('continues past 9 to 10', async () => {
    const { ta } = mount('9. nine');
    ta.setSelectionRange(7, 7);
    await fireEvent.keyDown(ta, { key: 'Enter', shiftKey: true });
    expect(ta.value).toBe('9. nine\n10. ');
  });
});

describe('OrderedListNode shows lines numbered by position', () => {
  afterEach(() => cleanup());

  it('shows a stored "1. 2. 3." and a stored "1. 1. 1." both as 1, 2, 3', () => {
    expect(mount('1. a\n2. b\n3. c').view.textContent).toBe('1. a\n2. b\n3. c');
    expect(mount('1. a\n1. b\n1. c').view.textContent).toBe('1. a\n2. b\n3. c');
  });
});

describe('ordered-list line helpers', () => {
  it('numberOrderedListLines follows the number above a line with none', () => {
    expect(numberOrderedListLines('1. a\n1. b\nc')).toBe('1. a\n1. b\n2. c');
    expect(numberOrderedListLines('5. e\nf')).toBe('5. e\n6. f');
    expect(numberOrderedListLines('2024 was a year')).toBe('1. 2024 was a year');
  });

  it('reads a line starting with a decimal as text, not as its number', () => {
    expect(numberOrderedListLines('1. flour\n3.5 cups milk')).toBe('1. flour\n2. 3.5 cups milk');
    expect(numberOrderedListLines('1.5')).toBe('1. 1.5');
    expect(orderedListDisplayLines('1. flour\n2. 3.5 cups milk')).toBe(
      '1. flour\n2. 3.5 cups milk'
    );
  });

  it('orderedListDisplayLines numbers by position whatever is stored', () => {
    expect(orderedListDisplayLines('10. a\n3. b')).toBe('1. a\n2. b');
  });

  it('insertOrderedListLineBreak never splits a number', () => {
    expect(insertOrderedListLineBreak('10. x', 1, 1)).toEqual({ value: '10. \n11. x', caret: 9 });
  });

  it('insertOrderedListLineBreak replaces a selection', () => {
    expect(insertOrderedListLineBreak('1. abcd', 4, 6)).toEqual({ value: '1. a\n2. d', caret: 8 });
  });
});
