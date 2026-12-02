/**
 * database-name-dialog.svelte: the field is seeded from initialValue when the
 * dialog opens, and typed text survives a later change of initialValue.
 */
import { describe, it, expect, afterEach } from 'vitest';
import { render, cleanup, waitFor, fireEvent } from '@testing-library/svelte';

import DatabaseNameDialog from '$lib/components/layout/database-name-dialog.svelte';

const baseProps = {
  title: 'Rename',
  label: 'Name',
  confirmLabel: 'Save',
  onConfirm: () => {}
};

function input(): HTMLInputElement {
  return document.getElementById('database-name-input') as HTMLInputElement;
}

describe('DatabaseNameDialog', () => {
  afterEach(() => cleanup());

  it('seeds the field from initialValue when it opens', async () => {
    render(DatabaseNameDialog, { props: { ...baseProps, open: true, initialValue: 'Alpha' } });
    await waitFor(() => expect(input()?.value).toBe('Alpha'));
  });

  it('keeps typed text when initialValue changes while the dialog is open', async () => {
    const { rerender } = render(DatabaseNameDialog, {
      props: { ...baseProps, open: true, initialValue: 'Alpha' }
    });
    await waitFor(() => expect(input()?.value).toBe('Alpha'));
    await fireEvent.input(input(), { target: { value: 'Typed' } });
    expect(input().value).toBe('Typed');

    await rerender({ ...baseProps, open: true, initialValue: 'Beta' });
    expect(input().value).toBe('Typed');
  });

  it('seeds again from the new initialValue on the next open', async () => {
    const { rerender } = render(DatabaseNameDialog, {
      props: { ...baseProps, open: true, initialValue: 'Alpha' }
    });
    await waitFor(() => expect(input()?.value).toBe('Alpha'));
    await rerender({ ...baseProps, open: false, initialValue: 'Beta' });
    await rerender({ ...baseProps, open: true, initialValue: 'Beta' });
    await waitFor(() => expect(input()?.value).toBe('Beta'));
  });
});
