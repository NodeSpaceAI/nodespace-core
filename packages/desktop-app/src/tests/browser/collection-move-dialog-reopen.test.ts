/**
 * CollectionMoveDialog — reopened while its exit animation is still running.
 *
 * bits-ui keeps a closed dialog's content mounted until the exit animation ends
 * (about 200 ms), so a dialog reopened inside that window reuses the same
 * content. It must still show the first choice, not the pick made before it
 * was closed. jsdom/Happy-DOM run no animations, so only a real browser can
 * see this.
 *
 * The app's stylesheet defines no exit animation today (the animate-out classes
 * on the dialog have no CSS behind them), so the content unmounts at once. The
 * test adds a 200 ms exit animation itself, to hold the behaviour for the day one
 * is added.
 */
import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import { render, cleanup, waitFor, fireEvent } from '@testing-library/svelte';
import '../../app.css';

import CollectionMoveDialog from '$lib/components/layout/collection-move-dialog.svelte';

const A = { id: 'a', name: 'Alpha' };
const B = { id: 'b', name: 'Beta' };

function select(): HTMLSelectElement | null {
  return document.getElementById('collection-move-target') as HTMLSelectElement | null;
}

function addExitAnimation(): HTMLStyleElement {
  const style = document.createElement('style');
  style.textContent = `
    @keyframes test-dialog-exit { from { opacity: 1; } to { opacity: 0; } }
    [data-slot="dialog-content"][data-state="closed"] { animation: test-dialog-exit 200ms linear forwards; }
  `;
  document.head.appendChild(style);
  return style;
}

describe('CollectionMoveDialog reopened during its exit animation', () => {
  let style: HTMLStyleElement;
  beforeEach(() => {
    style = addExitAnimation();
  });
  afterEach(() => {
    cleanup();
    style.remove();
  });

  it('shows the first choice again, not the earlier pick', async () => {
    const props = { name: 'X', targets: [A, B], onMove: () => {} };
    const { rerender } = render(CollectionMoveDialog, { props: { ...props, open: true } });
    await waitFor(() => expect(select()?.value).toBe('a'));
    await fireEvent.change(select()!, { target: { value: 'b' } });
    expect(select()!.value).toBe('b');

    await rerender({ ...props, open: false });
    // Still inside the exit animation: the old content is mounted and closing.
    const closing = document.querySelector('[data-slot="dialog-content"]');
    expect(closing?.getAttribute('data-state')).toBe('closed');

    await rerender({ ...props, open: true });
    await waitFor(() =>
      expect(
        document.querySelector('[data-slot="dialog-content"]')?.getAttribute('data-state')
      ).toBe('open')
    );
    expect(select()!.value).toBe('a');
  });
});
