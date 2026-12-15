/**
 * App-update status store: banner surfaces only on a real, un-dismissed update;
 * dismissal is per-version; download opens the location the payload names.
 */
import { describe, it, expect, beforeEach, vi } from 'vitest';
// Type-only, so it is erased before `vi.mock` hoisting and cannot pull the
// module under test in ahead of its own mocks.
import type { UpdateInstallView, UpdateStatus } from '$lib/stores/update-status.svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

// Capture each event's callback so tests can simulate the Rust events.
const eventCbs = new Map<string, (e: { payload: unknown }) => void>();
let eventCb: ((e: { payload: unknown }) => void) | null = null;
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (name: string, cb: (e: { payload: unknown }) => void) => {
    eventCbs.set(name, cb);
    if (name === 'update://available') eventCb = cb;
    return () => {};
  })
}));

function fire(name: string, payload: unknown) {
  eventCbs.get(name)?.({ payload });
}

const IDLE: UpdateInstallView = {
  installer_supplied: false,
  automatic: false,
  phase: 'idle',
  version: null,
  message: null,
  download_url: null
};
let installView: UpdateInstallView = IDLE;

// Default: the on-demand check finds no update; individual tests drive via events.
// Annotated rather than inferred: inference from this default alone would fix
// `latest` to `null` and the parameter list to zero-arity, rejecting both the
// forwarded `invoke` arguments and the tests that resolve a real `latest`.
const mockCheck = vi.fn(
  async (): Promise<UpdateStatus> => ({
    current: '0.2.0',
    latest: null,
    update_available: false,
    download_url: null
  })
);
const mockInvoke = vi.fn(async (...args: unknown[]): Promise<unknown> => {
  order.push(String(args[0]));
  if (args[0] === 'update_install_state_command') return installView;
  if (args[0] === 'check_for_update_command') return mockCheck();
  return undefined;
});
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...a: unknown[]) => mockInvoke(...a) })
);

// Rest parameter for the same reason as `mockInvoke` above: the call site
// forwards `openUrl`'s arguments, which a zero-arity inferred signature rejects.
const mockOpenUrl = vi.fn(async (..._args: unknown[]) => {});
vi.mock('$lib/utils/external-links', () => ({ openUrl: (...a: unknown[]) => mockOpenUrl(...a) }));

// Records the order of the flush and the apply.
const order: string[] = [];
const mockFlush = vi.fn(async () => {
  order.push('flush');
});
vi.mock('$lib/services/shared-node-store.svelte', () => ({
  sharedNodeStore: { flushAllPending: () => mockFlush() }
}));

import { updateStatus, FAILURE_MESSAGE_MAX } from '$lib/stores/update-status.svelte';

const DOWNLOAD_URL = 'https://example.test/releases/latest';

function fireUpdate(current: string, latest: string, download_url: string | null = DOWNLOAD_URL) {
  eventCb?.({ payload: { current, latest, update_available: true, download_url } });
}

describe('updateStatus store', () => {
  beforeEach(() => {
    localStorage.clear();
    updateStatus.stop();
    updateStatus.current = '';
    updateStatus.latest = null;
    updateStatus.available = false;
    updateStatus.downloadUrl = null;
    updateStatus.dismissedVersion = null;
    updateStatus.installerSupplied = false;
    updateStatus.automatic = false;
    updateStatus.phase = 'idle';
    updateStatus.installVersion = null;
    updateStatus.failureMessage = null;
    updateStatus.restarting = false;
    eventCb = null;
    eventCbs.clear();
    installView = IDLE;
    mockInvoke.mockClear();
    mockFlush.mockClear();
    order.length = 0;
    mockOpenUrl.mockClear();
  });

  it('does not show a banner before any update is known', async () => {
    await updateStatus.init();
    expect(updateStatus.showBanner).toBe(false);
  });

  it('shows the banner when an available update event arrives', async () => {
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0');
    expect(updateStatus.showBanner).toBe(true);
    expect(updateStatus.latest).toBe('0.3.0');
    expect(updateStatus.current).toBe('0.2.0');
  });

  it('dismiss hides the banner for that version and persists the choice', async () => {
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0');
    updateStatus.dismiss();
    expect(updateStatus.showBanner).toBe(false);
    expect(localStorage.getItem('ns:update-dismissed-version')).toBe('0.3.0');
  });

  it('re-shows the banner when a newer version ships after a dismissal', async () => {
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0');
    updateStatus.dismiss();
    expect(updateStatus.showBanner).toBe(false);
    fireUpdate('0.2.0', '0.4.0');
    expect(updateStatus.showBanner).toBe(true);
  });

  it('respects a persisted dismissal for the same version on init', async () => {
    localStorage.setItem('ns:update-dismissed-version', '0.3.0');
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0');
    expect(updateStatus.showBanner).toBe(false);
  });

  it('surfaces an available update reported by the on-demand check (post-reload)', async () => {
    mockCheck.mockResolvedValueOnce({
      current: '0.2.0',
      latest: '0.3.0',
      update_available: true,
      download_url: DOWNLOAD_URL
    });
    await updateStatus.init();
    expect(updateStatus.showBanner).toBe(true);
    expect(updateStatus.latest).toBe('0.3.0');
    expect(updateStatus.downloadUrl).toBe(DOWNLOAD_URL);
  });

  it("download opens the payload's download_url", async () => {
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0', 'https://example.test/somewhere-else');
    expect(updateStatus.canDownload).toBe(true);
    await updateStatus.download();
    expect(mockOpenUrl).toHaveBeenCalledTimes(1);
    expect(mockOpenUrl).toHaveBeenCalledWith('https://example.test/somewhere-else');
  });

  it('download is a no-op without a download_url', async () => {
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0', null);
    expect(updateStatus.showBanner).toBe(true);
    expect(updateStatus.canDownload).toBe(false);
    await updateStatus.download();
    expect(mockOpenUrl).not.toHaveBeenCalled();
  });

  it('download logs instead of throwing when the download location cannot be opened', async () => {
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0', 'not-a-url');
    mockOpenUrl.mockRejectedValueOnce(new Error('Invalid URL protocol'));
    await expect(updateStatus.download()).resolves.toBeUndefined();
    expect(mockOpenUrl).toHaveBeenCalledWith('not-a-url');
  });

  it('a payload that omits download_url is treated as having none', async () => {
    await updateStatus.init();
    eventCb?.({ payload: { current: '0.2.0', latest: '0.3.0', update_available: true } });
    expect(updateStatus.showBanner).toBe(true);
    expect(updateStatus.downloadUrl).toBeNull();
    expect(updateStatus.canDownload).toBe(false);
  });

  it('a later payload without a download_url clears the earlier one', async () => {
    await updateStatus.init();
    fireUpdate('0.2.0', '0.3.0');
    expect(updateStatus.canDownload).toBe(true);
    fireUpdate('0.2.0', '0.4.0', null);
    expect(updateStatus.canDownload).toBe(false);
    await updateStatus.download();
    expect(mockOpenUrl).not.toHaveBeenCalled();
  });

  describe('when the app installs updates itself', () => {
    const AUTO: UpdateInstallView = { ...IDLE, installer_supplied: true, automatic: true };

    it('stays quiet while the update downloads, even though the check found it', async () => {
      installView = { ...AUTO, phase: 'downloading', version: '0.3.0' };
      mockCheck.mockResolvedValueOnce({
        current: '0.2.0',
        latest: '0.3.0',
        update_available: true,
        download_url: DOWNLOAD_URL
      });
      await updateStatus.init();
      expect(updateStatus.phase).toBe('downloading');
      expect(updateStatus.banner).toBe('none');
      fire('update://progress', { version: '0.3.0', downloaded: 5, total: 10 });
      expect(updateStatus.showBanner).toBe(false);
    });

    it('offers Restart to update once the update is staged', async () => {
      installView = AUTO;
      await updateStatus.init();
      fire('update://progress', { version: '0.3.0', downloaded: 5, total: 10 });
      expect(updateStatus.banner).toBe('none');
      fire('update://ready', { version: '0.3.0' });
      expect(updateStatus.banner).toBe('ready');
      expect(updateStatus.bannerVersion).toBe('0.3.0');
    });

    it('reads a staged update after a reload', async () => {
      installView = { ...AUTO, phase: 'ready', version: '0.3.0' };
      await updateStatus.init();
      expect(updateStatus.banner).toBe('ready');
      expect(updateStatus.installerSupplied).toBe(true);
    });

    it('Restart to update flushes pending writes, then asks the app to apply the update', async () => {
      installView = { ...AUTO, phase: 'ready', version: '0.3.0' };
      await updateStatus.init();
      order.length = 0;
      await updateStatus.restartToUpdate();
      expect(order).toEqual(['flush', 'apply_update_command']);
      expect(updateStatus.restarting).toBe(true);
    });

    it('Restart to update still applies when the flush fails', async () => {
      installView = { ...AUTO, phase: 'ready', version: '0.3.0' };
      await updateStatus.init();
      mockFlush.mockRejectedValueOnce(new Error('daemon unreachable'));
      await updateStatus.restartToUpdate();
      expect(mockInvoke).toHaveBeenCalledWith('apply_update_command');
    });

    it('the failure message is shown on one line and cut short', async () => {
      installView = AUTO;
      await updateStatus.init();
      fire('update://failed', {
        version: '0.3.0',
        message: 'checksum\n  mismatch',
        download_url: DOWNLOAD_URL
      });
      expect(updateStatus.failureText).toBe('checksum mismatch');
      fire('update://failed', { version: '0.3.0', message: 'x'.repeat(500), download_url: null });
      expect(updateStatus.failureText).toHaveLength(FAILURE_MESSAGE_MAX);
      expect(updateStatus.failureText?.endsWith('…')).toBe(true);
    });

    it('dismissing the plain banner does not hide Restart to update for the same version', async () => {
      mockCheck.mockResolvedValueOnce({
        current: '0.2.0',
        latest: '0.3.0',
        update_available: true,
        download_url: DOWNLOAD_URL
      });
      installView = { ...AUTO, automatic: false };
      await updateStatus.init();
      updateStatus.dismiss();
      expect(updateStatus.banner).toBe('none');
      updateStatus.automatic = true;
      fire('update://ready', { version: '0.3.0' });
      expect(updateStatus.banner).toBe('ready');
    });

    it('a rejected apply re-reads the install state and stops restarting', async () => {
      installView = { ...AUTO, phase: 'ready', version: '0.3.0' };
      await updateStatus.init();
      installView = {
        ...AUTO,
        phase: 'failed',
        version: '0.3.0',
        message: 'disk full',
        download_url: DOWNLOAD_URL
      };
      mockInvoke.mockRejectedValueOnce(new Error('disk full'));
      await updateStatus.restartToUpdate();
      expect(updateStatus.restarting).toBe(false);
      expect(updateStatus.banner).toBe('failed');
      expect(updateStatus.downloadUrl).toBe(DOWNLOAD_URL);
    });

    it('a failure shows its message and the download link', async () => {
      installView = AUTO;
      await updateStatus.init();
      fire('update://failed', { version: '0.3.0', message: 'checksum mismatch', download_url: DOWNLOAD_URL });
      expect(updateStatus.banner).toBe('failed');
      expect(updateStatus.failureMessage).toBe('checksum mismatch');
      expect(updateStatus.canDownload).toBe(true);
      await updateStatus.download();
      expect(mockOpenUrl).toHaveBeenCalledWith(DOWNLOAD_URL);
    });

    it('dismissing the ready notice hides it for that version', async () => {
      installView = { ...AUTO, phase: 'ready', version: '0.3.0' };
      await updateStatus.init();
      updateStatus.dismiss();
      expect(updateStatus.banner).toBe('none');
      expect(localStorage.getItem('ns:update-dismissed-version')).toBe('ready:0.3.0');
    });

    it('with automatic updates off a found update gets the download banner', async () => {
      installView = { ...AUTO, automatic: false, phase: 'ready', version: '0.3.0' };
      mockCheck.mockResolvedValueOnce({
        current: '0.2.0',
        latest: '0.3.0',
        update_available: true,
        download_url: DOWNLOAD_URL
      });
      await updateStatus.init();
      expect(updateStatus.banner).toBe('available');
    });

    it('turning automatic updates on saves it and checks again', async () => {
      installView = { ...AUTO, automatic: false };
      await updateStatus.init();
      mockInvoke.mockClear();
      await updateStatus.setAutomatic(true);
      expect(mockInvoke).toHaveBeenCalledWith('set_automatic_updates_command', { enabled: true });
      expect(mockInvoke).toHaveBeenCalledWith('check_for_update_command');
    });

    it('turning automatic updates off saves it without a check', async () => {
      installView = AUTO;
      await updateStatus.init();
      mockInvoke.mockClear();
      await updateStatus.setAutomatic(false);
      expect(mockInvoke).toHaveBeenCalledWith('set_automatic_updates_command', { enabled: false });
      expect(mockInvoke).not.toHaveBeenCalledWith('check_for_update_command');
      expect(updateStatus.automatic).toBe(false);
    });
  });
});
