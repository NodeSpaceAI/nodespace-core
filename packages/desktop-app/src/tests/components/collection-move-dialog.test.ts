/**
 * collection-move-dialog.svelte: it starts on the first choice each time it
 * opens, and a changed list of choices while it is open keeps the person's pick.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup, waitFor, fireEvent } from '@testing-library/svelte';

import CollectionMoveDialog from '$lib/components/layout/collection-move-dialog.svelte';

const A = { id: 'a', name: 'Alpha' };
const B = { id: 'b', name: 'Beta' };
const C = { id: 'c', name: 'Gamma' };

function select(): HTMLSelectElement {
  return document.getElementById('collection-move-target') as HTMLSelectElement;
}

describe('CollectionMoveDialog', () => {
  afterEach(() => cleanup());

  it('starts on the first choice and moves into the picked one', async () => {
    const onMove = vi.fn();
    render(CollectionMoveDialog, { props: { open: true, name: 'X', targets: [A, B], onMove } });
    await waitFor(() => expect(select()?.value).toBe('a'));
    await fireEvent.change(select(), { target: { value: 'b' } });
    const move = [...document.querySelectorAll('button')].find((b) => b.textContent?.trim() === 'Move')!;
    await fireEvent.click(move);
    expect(onMove).toHaveBeenCalledWith('b');
  });

  it('moves into the first choice when the person picks nothing', async () => {
    const onMove = vi.fn();
    render(CollectionMoveDialog, { props: { open: true, name: 'X', targets: [A, B], onMove } });
    await waitFor(() => expect(select()?.value).toBe('a'));
    const move = [...document.querySelectorAll('button')].find((b) => b.textContent?.trim() === 'Move')!;
    expect(move.hasAttribute('disabled')).toBe(false);
    await fireEvent.click(move);
    expect(onMove).toHaveBeenCalledWith('a');
  });

  it('keeps the pick when the list of choices changes while open', async () => {
    const { rerender } = render(CollectionMoveDialog, {
      props: { open: true, name: 'X', targets: [A, B], onMove: () => {} }
    });
    await waitFor(() => expect(select()?.value).toBe('a'));
    await fireEvent.change(select(), { target: { value: 'b' } });
    await rerender({ open: true, name: 'X', targets: [C, B, A], onMove: () => {} });
    expect(select().value).toBe('b');
  });

  it('starts on the first choice again the next time it opens', async () => {
    const props = { name: 'X', targets: [A, B], onMove: () => {} };
    const { rerender } = render(CollectionMoveDialog, { props: { ...props, open: true } });
    await waitFor(() => expect(select()?.value).toBe('a'));
    await fireEvent.change(select(), { target: { value: 'b' } });
    await rerender({ ...props, open: false });
    await rerender({ ...props, open: true });
    await waitFor(() => expect(select()?.value).toBe('a'));
  });
});
