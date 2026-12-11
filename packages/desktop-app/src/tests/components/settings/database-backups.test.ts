/**
 * DatabaseBackups — where a database's backups are, and deleting one. The
 * newest, the copy from before the latest upgrade, offers no Delete, and a
 * deletion waits for a confirm.
 */
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

const listDatabaseBackups = vi.fn();
const deleteDatabaseBackup = vi.fn();
vi.mock('$lib/services/database-upgrade', () => ({
  listDatabaseBackups: (id: string | null) => listDatabaseBackups(id),
  deleteDatabaseBackup: (id: string | null, name: string) => deleteDatabaseBackup(id, name)
}));

import DatabaseBackups from '$lib/components/settings/sections/database-backups.svelte';

const folder = '/Users/u/.nodespace/backups/nodespace.db-1a2b3c4d';
const newest = {
  name: '20270301T000000Z-level3-0.4.0',
  path: `${folder}/20270301T000000Z-level3-0.4.0`,
  takenAt: '2027-03-01T00:00:00+00:00',
  level: 3,
  sizeBytes: 2048,
  latest: true
};
const older = {
  name: '20270101T000000Z-level2-0.3.18',
  path: `${folder}/20270101T000000Z-level2-0.3.18`,
  takenAt: '2027-01-01T00:00:00+00:00',
  level: 2,
  sizeBytes: 1024,
  latest: false
};

describe('DatabaseBackups', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listDatabaseBackups.mockResolvedValue({ folder, backups: [newest, older] });
  });

  it('shows where the backups are, and offers Delete on all but the newest', async () => {
    render(DatabaseBackups, { databaseId: 'db1' });

    expect((await screen.findByTestId('backups-folder')).textContent?.trim()).toBe(folder);
    expect(listDatabaseBackups).toHaveBeenCalledWith('db1');
    expect(screen.getByText(newest.path)).toBeTruthy();
    expect(screen.getByText(older.path)).toBeTruthy();
    expect(screen.getAllByRole('button', { name: 'Delete' })).toHaveLength(1);
    expect(screen.getByText('kept')).toBeTruthy();
  });

  it('deletes a backup only after a confirm, then lists again', async () => {
    deleteDatabaseBackup.mockResolvedValue(older.path);
    render(DatabaseBackups, { databaseId: 'db1' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Delete' }));
    expect(deleteDatabaseBackup).not.toHaveBeenCalled();

    listDatabaseBackups.mockResolvedValue({ folder, backups: [newest] });
    const dialog = await screen.findByRole('dialog');
    const confirm = Array.from(dialog.querySelectorAll('button')).find(
      (b) => b.textContent?.trim() === 'Delete'
    );
    await fireEvent.click(confirm!);

    await waitFor(() => expect(deleteDatabaseBackup).toHaveBeenCalledWith('db1', older.name));
    await waitFor(() => expect(screen.queryByText(older.path)).toBeNull());
  });

  it('shows the refusal instead of swallowing it', async () => {
    deleteDatabaseBackup.mockRejectedValue('an upgrade of the database is running');
    render(DatabaseBackups, { databaseId: 'db1' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Delete' }));
    const dialog = await screen.findByRole('dialog');
    const confirm = Array.from(dialog.querySelectorAll('button')).find(
      (b) => b.textContent?.trim() === 'Delete'
    );
    await fireEvent.click(confirm!);

    expect(await screen.findByText('an upgrade of the database is running')).toBeTruthy();
  });

  it('says when there are no backups yet', async () => {
    listDatabaseBackups.mockResolvedValue({ folder, backups: [] });
    render(DatabaseBackups, { databaseId: 'db1' });

    expect(await screen.findByText('No backups yet.')).toBeTruthy();
  });
});
