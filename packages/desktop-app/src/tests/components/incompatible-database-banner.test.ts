/**
 * IncompatibleDatabaseBanner — the explanation and way out shown when the
 * daemon refused a database another version of NodeSpace created. Moving the
 * database aside must take an explicit confirm, and a refusal from the backend
 * must be shown rather than swallowed.
 */

import { describe, it, expect, beforeEach, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

const getIncompatibleDatabase = vi.fn();
const resetIncompatibleDatabase = vi.fn();
const retryDaemonStart = vi.fn();
const retryDatabaseUpgrade = vi.fn();
const getUpgradeFailureReport = vi.fn();
vi.mock('$lib/services/daemon-status', () => ({
  getIncompatibleDatabase: () => getIncompatibleDatabase(),
  resetIncompatibleDatabase: () => resetIncompatibleDatabase(),
  retryDaemonStart: () => retryDaemonStart(),
  retryDatabaseUpgrade: () => retryDatabaseUpgrade(),
  getUpgradeFailureReport: () => getUpgradeFailureReport()
}));

import IncompatibleDatabaseBanner from '$lib/components/layout/incompatible-database-banner.svelte';

const record = {
  kind: 'schema',
  databasePath: '/Users/u/.nodespace/database/nodespace.db',
  detail: 'relationship: missing reverse_relationship_type',
  detectedAt: '2026-09-28T10:00:00Z',
  upgradeFailure: null
};

describe('IncompatibleDatabaseBanner', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    getIncompatibleDatabase.mockResolvedValue(record);
  });

  it('explains the problem and names the refused database', async () => {
    render(IncompatibleDatabaseBanner);

    expect(screen.getByRole('alert').textContent).toContain(
      "This database was created by a different version of NodeSpace and can't be opened."
    );
    expect(await screen.findByText(record.databasePath)).toBeTruthy();
    // No generic Retry: retrying cannot fix an incompatible database.
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
  });

  it('moves the database aside only after an explicit confirm', async () => {
    resetIncompatibleDatabase.mockResolvedValue({
      backupPath: `${record.databasePath}.incompatible-20260928-101500`,
      status: 'healthy'
    });
    render(IncompatibleDatabaseBanner);

    await fireEvent.click(screen.getByRole('button', { name: 'Start fresh…' }));
    expect(resetIncompatibleDatabase).not.toHaveBeenCalled();

    await fireEvent.click(screen.getByRole('button', { name: 'Move aside and start fresh' }));
    await waitFor(() => expect(resetIncompatibleDatabase).toHaveBeenCalledTimes(1));
  });

  it('cancel backs out of the confirm without moving anything', async () => {
    render(IncompatibleDatabaseBanner);

    await fireEvent.click(screen.getByRole('button', { name: 'Start fresh…' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));

    expect(screen.getByRole('button', { name: 'Start fresh…' })).toBeTruthy();
    expect(resetIncompatibleDatabase).not.toHaveBeenCalled();
  });

  it('shows the backend refusal instead of swallowing it', async () => {
    resetIncompatibleDatabase.mockRejectedValue(
      'the NodeSpace background service is running, so its database is in use'
    );
    render(IncompatibleDatabaseBanner);

    await fireEvent.click(screen.getByRole('button', { name: 'Start fresh…' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Move aside and start fresh' }));

    expect(
      await screen.findByText(
        "Couldn't move the database aside: the NodeSpace background service is running, so its database is in use"
      )
    ).toBeTruthy();
  });

  it('for an unusable registry offers Retry, never moving a database aside', async () => {
    getIncompatibleDatabase.mockResolvedValue({
      kind: 'registry',
      databasePath: '/Users/u/.nodespace/databases.toml',
      detail: 'the file is empty',
      detectedAt: '2026-11-03T10:00:00Z',
      upgradeFailure: null
    });
    retryDaemonStart.mockResolvedValue('healthy');
    render(IncompatibleDatabaseBanner);

    expect(await screen.findByText('/Users/u/.nodespace/databases.toml')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain("can't read its list of databases");
    expect(screen.queryByRole('button', { name: 'Start fresh…' })).toBeNull();

    await fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(retryDaemonStart).toHaveBeenCalledTimes(1));
    expect(resetIncompatibleDatabase).not.toHaveBeenCalled();
  });

  describe('after an upgrade that did not finish', () => {
    const backupPath = '/Users/u/.nodespace/backups/nodespace.db-1a2b3c4d/20270101T000000Z-level2-0.4.0';
    function failed(reason: string, withBackup = true) {
      return {
        ...record,
        detail: 'the upgrade did not finish',
        upgradeFailure: {
          reason,
          fromLevel: 2,
          toLevel: 3,
          step: reason === 'stepFailed' ? 3 : null,
          hashBefore: 'before',
          hashTarget: 'target',
          error: 'boom',
          backupPath: withBackup ? backupPath : null,
          interruptions: 0,
          failedAt: '2027-01-01T00:00:00Z'
        }
      };
    }

    it('says the data is as it was, the plain reason and where the backup is', async () => {
      getIncompatibleDatabase.mockResolvedValue(failed('stepFailed'));
      render(IncompatibleDatabaseBanner);

      expect(await screen.findByText(new RegExp(backupPath))).toBeTruthy();
      const text = screen.getByRole('alert').textContent ?? '';
      expect(text).toContain('The update of your database did not finish. Your data is as it was.');
      expect(text).toContain('A step of the upgrade failed.');
      // Retrying is the way forward, not moving the database aside.
      expect(screen.queryByRole('button', { name: 'Start fresh…' })).toBeNull();
    });

    it('names an interruption as the reason', async () => {
      getIncompatibleDatabase.mockResolvedValue(failed('interrupted'));
      render(IncompatibleDatabaseBanner);

      expect(await screen.findByText(/The upgrade was interrupted/)).toBeTruthy();
    });

    it('after a failed disk space check says why no upgrade ran', async () => {
      getIncompatibleDatabase.mockResolvedValue(failed('notEnoughSpace', false));
      render(IncompatibleDatabaseBanner);

      expect(await screen.findByText(/no upgrade ran/)).toBeTruthy();
      const text = screen.getByRole('alert').textContent ?? '';
      expect(text).toContain('not enough free disk space');
      expect(text).toContain('Your database is as it was.');
    });

    it('tries the upgrade again when asked', async () => {
      getIncompatibleDatabase.mockResolvedValue(failed('stepFailed'));
      retryDatabaseUpgrade.mockResolvedValue('healthy');
      render(IncompatibleDatabaseBanner);

      await fireEvent.click(await screen.findByRole('button', { name: 'Try again' }));
      await waitFor(() => expect(retryDatabaseUpgrade).toHaveBeenCalledTimes(1));
      expect(retryDaemonStart).not.toHaveBeenCalled();
    });

    it('copies the report for getting help', async () => {
      getIncompatibleDatabase.mockResolvedValue(failed('stepFailed'));
      getUpgradeFailureReport.mockResolvedValue('NodeSpace database upgrade: StepFailed');
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(window.navigator, 'clipboard', { value: { writeText }, configurable: true });
      render(IncompatibleDatabaseBanner);

      await fireEvent.click(await screen.findByRole('button', { name: 'Copy report' }));

      await waitFor(() =>
        expect(writeText).toHaveBeenCalledWith('NodeSpace database upgrade: StepFailed')
      );
      expect(await screen.findByRole('button', { name: 'Report copied' })).toBeTruthy();
    });
  });
});
