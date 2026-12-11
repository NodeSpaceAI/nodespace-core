/**
 * DatabaseUpgradeFailed — what the app shows in place of the workspace when
 * the active database's upgrade did not finish as it was opened: the data is
 * as it was, the plain reason and where the backup is, with Try again, Copy
 * report, and the other databases to open.
 */
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

const store = vi.hoisted(() => ({
  activeDatabaseId: 'b' as string | null,
  databases: [] as { id: string; name: string; status: string }[],
  retryUpgrade: vi.fn(),
  switchTo: vi.fn()
}));
vi.mock('$lib/stores/database.svelte', () => ({ databaseStore: store }));

import DatabaseUpgradeFailed from '$lib/components/layout/database-upgrade-failed.svelte';

const failed = {
  failure: {
    reason: 'interrupted' as const,
    fromLevel: 2,
    toLevel: 3,
    step: null,
    hashBefore: 'h',
    hashTarget: 't',
    error: 'the upgrade stopped before it finished',
    backupPath: '/backups/work.sqlite-1a2b3c4d/20270101T000000Z-level2-0.4.0',
    interruptions: 2,
    failedAt: '2027-01-01T00:00:00Z'
  },
  report: 'NodeSpace database upgrade: Interrupted'
};

describe('DatabaseUpgradeFailed', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    store.databases = [
      { id: 'a', name: 'Personal', status: 'open' },
      { id: 'b', name: 'Work', status: 'closed' }
    ];
  });

  it('says the data is as it was, the plain reason and where the backup is', () => {
    render(DatabaseUpgradeFailed, { failed });

    const text = screen.getByRole('alert').textContent ?? '';
    expect(text).toContain('The update of your database did not finish. Your data is as it was.');
    expect(text).toContain('The upgrade was interrupted');
    expect(text).toContain(failed.failure.backupPath);
  });

  it('tries the upgrade again through the store', async () => {
    render(DatabaseUpgradeFailed, { failed });
    await fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(store.retryUpgrade).toHaveBeenCalledTimes(1));
  });

  it('copies the report', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(window.navigator, 'clipboard', { value: { writeText }, configurable: true });
    render(DatabaseUpgradeFailed, { failed });

    await fireEvent.click(screen.getByRole('button', { name: 'Copy report' }));

    await waitFor(() => expect(writeText).toHaveBeenCalledWith(failed.report));
  });

  it('offers the other databases to open', async () => {
    render(DatabaseUpgradeFailed, { failed });

    expect(screen.queryByRole('button', { name: 'Work' })).toBeNull();
    await fireEvent.click(screen.getByRole('button', { name: 'Personal' }));
    expect(store.switchTo).toHaveBeenCalledWith('a');
  });
});
