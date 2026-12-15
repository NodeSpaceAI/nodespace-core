/**
 * update-banner component: the Download button is offered only when the update
 * source named a download location, and "Later" is offered either way.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, screen, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {})
}));
import { mockTauriCore } from '../helpers/mock-tauri-core';

const mockInvoke = vi.fn(async (..._args: unknown[]): Promise<unknown> => undefined);
vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...a: unknown[]) => mockInvoke(...a) })
);

const mockOpenUrl = vi.fn(async (..._args: unknown[]) => {});
vi.mock('$lib/services/shared-node-store.svelte', () => ({
  sharedNodeStore: { flushAllPending: vi.fn(async () => {}) }
}));
vi.mock('$lib/utils/external-links', () => ({ openUrl: (...a: unknown[]) => mockOpenUrl(...a) }));

import { updateStatus } from '$lib/stores/update-status.svelte';
import UpdateBanner from '$lib/components/update-banner.svelte';

const DOWNLOAD_URL = 'https://example.test/releases/latest';

function setUpdate(downloadUrl: string | null) {
  updateStatus.current = '0.2.0';
  updateStatus.latest = '0.3.0';
  updateStatus.available = true;
  updateStatus.downloadUrl = downloadUrl;
}

describe('UpdateBanner', () => {
  beforeEach(() => {
    localStorage.clear();
    updateStatus.current = '';
    updateStatus.latest = null;
    updateStatus.available = false;
    updateStatus.downloadUrl = null;
    updateStatus.dismissedVersion = null;
    updateStatus.automatic = false;
    updateStatus.phase = 'idle';
    updateStatus.installVersion = null;
    updateStatus.failureMessage = null;
    updateStatus.restarting = false;
    mockOpenUrl.mockClear();
    mockInvoke.mockClear();
  });

  afterEach(() => {
    cleanup();
  });

  it('renders Download when the update names a download location', () => {
    setUpdate(DOWNLOAD_URL);
    render(UpdateBanner);

    expect(screen.getByRole('button', { name: 'Download' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Dismiss update notice' })).toBeTruthy();
  });

  it('opens the named download location when Download is clicked', async () => {
    setUpdate(DOWNLOAD_URL);
    render(UpdateBanner);

    await fireEvent.click(screen.getByRole('button', { name: 'Download' }));

    await waitFor(() => expect(mockOpenUrl).toHaveBeenCalledWith(DOWNLOAD_URL));
  });

  it('shows the new version but no Download when the update names no download location', () => {
    setUpdate(null);
    render(UpdateBanner);

    expect(screen.getByText('0.3.0')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Download' })).toBeNull();
    expect(screen.getByRole('button', { name: 'Dismiss update notice' })).toBeTruthy();
  });

  it('renders nothing when no update is available', () => {
    render(UpdateBanner);

    expect(screen.queryByRole('status')).toBeNull();
  });

  it('shows nothing while the app downloads the update itself', () => {
    setUpdate(DOWNLOAD_URL);
    updateStatus.automatic = true;
    updateStatus.phase = 'downloading';
    updateStatus.installVersion = '0.3.0';
    render(UpdateBanner);

    expect(screen.queryByRole('status')).toBeNull();
  });

  it('offers Restart to update once the update is staged, and clicking it applies it', async () => {
    setUpdate(DOWNLOAD_URL);
    updateStatus.automatic = true;
    updateStatus.phase = 'ready';
    updateStatus.installVersion = '0.3.0';
    render(UpdateBanner);

    expect(screen.getByText(/is ready to install/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Download' })).toBeNull();
    await fireEvent.click(screen.getByRole('button', { name: 'Restart to update' }));

    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('apply_update_command'));
    expect(screen.getByRole('button', { name: 'Restarting…' })).toBeTruthy();
  });

  it('shows the download banner instead of Restart to update when automatic updates are off', () => {
    setUpdate(DOWNLOAD_URL);
    updateStatus.phase = 'ready';
    updateStatus.installVersion = '0.3.0';
    render(UpdateBanner);

    expect(screen.getByRole('button', { name: 'Download' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Restart to update' })).toBeNull();
  });

  it('after a failed install shows a short message and the download link', async () => {
    updateStatus.current = '0.2.0';
    updateStatus.automatic = true;
    updateStatus.phase = 'failed';
    updateStatus.installVersion = '0.3.0';
    updateStatus.failureMessage = 'checksum mismatch';
    updateStatus.downloadUrl = DOWNLOAD_URL;
    render(UpdateBanner);

    expect(screen.getByText(/could not be installed/)).toBeTruthy();
    expect(screen.getByText('checksum mismatch')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Restart to update' })).toBeNull();
    await fireEvent.click(screen.getByRole('button', { name: 'Download' }));
    await waitFor(() => expect(mockOpenUrl).toHaveBeenCalledWith(DOWNLOAD_URL));
  });

  it('shows the failure message as text, never as markup', () => {
    updateStatus.automatic = true;
    updateStatus.phase = 'failed';
    updateStatus.installVersion = '0.3.0';
    updateStatus.failureMessage = '<b>not bold</b>';
    render(UpdateBanner);

    expect(screen.getByText('<b>not bold</b>')).toBeTruthy();
    expect(document.querySelector('.update-banner b')).toBeNull();
  });

  it('after a failure with no download link offers no download', () => {
    updateStatus.automatic = true;
    updateStatus.phase = 'failed';
    updateStatus.installVersion = '0.3.0';
    updateStatus.failureMessage = 'disk full';
    updateStatus.downloadUrl = null;
    render(UpdateBanner);

    expect(screen.getByText('disk full')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Download' })).toBeNull();
    expect(screen.queryByText(/Download it to install it yourself/)).toBeNull();
  });
});
