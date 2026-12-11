/**
 * The upgrade banners: the progress line shown while the daemon upgrades a
 * database, which waits a couple of seconds so a quick upgrade shows nothing,
 * and the one-time notice after an upgrade that names where the backup is.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

const getDatabaseUpgrade = vi.fn();
let reconnectListener: (() => void) | null = null;
vi.mock('$lib/services/daemon-status', () => ({
  getDatabaseUpgrade: () => getDatabaseUpgrade(),
  onDaemonReconnect: (cb: () => void) => {
    reconnectListener = cb;
    return () => {
      reconnectListener = null;
    };
  }
}));

const takeUpgradeNotice = vi.fn();
vi.mock('$lib/services/database-upgrade', async (importOriginal) => {
  const actual = await importOriginal<typeof import('$lib/services/database-upgrade')>();
  return { ...actual, takeUpgradeNotice: (id: string | null) => takeUpgradeNotice(id) };
});

const store = vi.hoisted(() => ({ activeDatabaseId: null as string | null }));
vi.mock('$lib/stores/database.svelte', () => ({ databaseStore: store }));

import DatabaseUpgradingBanner from '$lib/components/layout/database-upgrading-banner.svelte';
import UpgradeNoticeBanner from '$lib/components/layout/upgrade-notice-banner.svelte';

describe('DatabaseUpgradingBanner', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    getDatabaseUpgrade.mockResolvedValue({
      databasePath: '/Users/u/.nodespace/database/nodespace.db',
      fromLevel: 2,
      toLevel: 3,
      startedAt: '2027-01-01T00:00:00Z'
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('shows a progress line only once the upgrade has run a couple of seconds', async () => {
    render(DatabaseUpgradingBanner);
    await vi.advanceTimersByTimeAsync(1500);
    expect(screen.queryByRole('status')).toBeNull();

    await vi.advanceTimersByTimeAsync(600);
    const line = screen.getByRole('status');
    expect(line.textContent).toContain('Updating your database to the new version of NodeSpace');
    expect(line.textContent).toContain('/Users/u/.nodespace/database/nodespace.db');
  });

  it('shows nothing for an open with no upgrade on record, however long it takes', async () => {
    getDatabaseUpgrade.mockResolvedValue(null);
    render(DatabaseUpgradingBanner);
    await vi.advanceTimersByTimeAsync(5000);
    expect(screen.queryByRole('status')).toBeNull();
  });

  it('shows the line once an upgrade starts while a database is opening', async () => {
    getDatabaseUpgrade.mockResolvedValue(null);
    render(DatabaseUpgradingBanner);
    await vi.advanceTimersByTimeAsync(2500);
    expect(screen.queryByRole('status')).toBeNull();

    getDatabaseUpgrade.mockResolvedValue({
      databasePath: '/Users/u/work.sqlite',
      fromLevel: 2,
      toLevel: 3,
      startedAt: '2027-01-01T00:00:00Z'
    });
    await vi.advanceTimersByTimeAsync(1000);
    expect(screen.getByRole('status').textContent).toContain('/Users/u/work.sqlite');
  });
});

describe('UpgradeNoticeBanner', () => {
  const notice = {
    fromLevel: 2,
    toLevel: 3,
    upgradedAt: '2027-01-01T00:00:00Z',
    keepDays: 30,
    backupPath: '/Users/u/.nodespace/backups/nodespace.db-1a2b3c4d/20270101T000000Z-level2-0.4.0'
  };

  beforeEach(() => {
    vi.clearAllMocks();
    reconnectListener = null;
    store.activeDatabaseId = null;
  });

  it('after an upgrade says once where the copy of the old database is kept', async () => {
    // The daemon is not up when the banner mounts; the notice is taken once it is.
    takeUpgradeNotice
      .mockRejectedValueOnce('the daemon is starting')
      .mockResolvedValueOnce(notice)
      .mockResolvedValue(null);
    render(UpgradeNoticeBanner);
    await waitFor(() => expect(takeUpgradeNotice).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole('status')).toBeNull();

    reconnectListener?.();

    const banner = await screen.findByRole('status');
    expect(banner.textContent).toContain(
      `NodeSpace updated your database to the new version. A copy of the old one is kept at ${notice.backupPath} for 30 days.`
    );
    expect(takeUpgradeNotice).toHaveBeenCalledWith(null);

    // A later reconnect finds no notice and leaves the one shown alone.
    const asked = takeUpgradeNotice.mock.calls.length;
    reconnectListener?.();
    await waitFor(() => expect(takeUpgradeNotice).toHaveBeenCalledTimes(asked + 1));
    expect(screen.getByRole('status')).toBeTruthy();

    await fireEvent.click(screen.getByRole('button', { name: 'Dismiss' }));
    expect(screen.queryByRole('status')).toBeNull();
  });

  it('asks for the notice of the active database when it mounts', async () => {
    store.activeDatabaseId = 'db2';
    takeUpgradeNotice.mockResolvedValue(notice);
    render(UpgradeNoticeBanner);

    expect(await screen.findByRole('status')).toBeTruthy();
    expect(takeUpgradeNotice).toHaveBeenCalledWith('db2');
  });

  it('shows nothing when there was no upgrade', async () => {
    takeUpgradeNotice.mockResolvedValue(null);
    render(UpgradeNoticeBanner);
    reconnectListener?.();
    await waitFor(() => expect(takeUpgradeNotice).toHaveBeenCalled());
    expect(screen.queryByRole('status')).toBeNull();
  });
});
