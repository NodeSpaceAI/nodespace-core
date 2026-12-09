/**
 * AppShell's setup wizard: a first launch opens the full wizard, an onboarded
 * install with a blank identity gets the identity nudge, and Settings opens the
 * same wizard again as a re-run. Closing it unmounts it and tells the opener.
 *
 * The wizard is stood in for by a stub that records the props it is mounted
 * with; the rest of the chrome is stubbed as in the other AppShell tests.
 */
import { describe, it, expect, afterEach, beforeEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';
import { flushSync } from 'svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

const mockInvoke = vi.fn();
import { mockTauriCore } from '../helpers/mock-tauri-core';
vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...args: unknown[]) => mockInvoke(...args) })
);
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
  emit: vi.fn(() => Promise.resolve())
}));

interface WizardProps {
  identityOnly?: boolean;
  rerun?: boolean;
  onClose: () => void;
}
const mounted = vi.hoisted(() => ({ props: [] as WizardProps[] }));

vi.mock('$lib/components/onboarding/onboarding-wizard.svelte', () => ({
  default: (_anchor: unknown, props: WizardProps) => {
    mounted.props.push(props);
  }
}));
vi.mock('$lib/components/layout/navigation-sidebar.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/layout/pane-manager.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/status-bar.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/references/node-ref-preview.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/conflict-toast.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/update-banner.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/settings/import-options-modal.svelte', () => ({ default: () => {} }));
vi.mock('$lib/stores/update-status.svelte', () => ({
  updateStatus: { init: () => Promise.resolve(), stop: () => {} }
}));

import AppShell from '$lib/components/layout/app-shell.svelte';
import { setupWizardStore } from '$lib/stores/setup-wizard.svelte';

function launch({ completed, backfill }: { completed: boolean; backfill: boolean }) {
  mockInvoke.mockImplementation((cmd: string) => {
    if (cmd === 'check_onboarding_status') return Promise.resolve({ completed });
    if (cmd === 'should_prompt_identity_backfill') return Promise.resolve(backfill);
    if (cmd === 'list_databases') return Promise.resolve({ databases: [], defaultDatabaseId: null });
    if (cmd === 'initial_database_id') return Promise.resolve(null);
    return Promise.resolve(cmd === 'get_stale_root_count' ? 0 : []);
  });
  render(AppShell);
}

const last = () => mounted.props[mounted.props.length - 1];

describe('AppShell setup wizard', () => {
  beforeEach(() => {
    mounted.props = [];
    mockInvoke.mockReset();
    localStorage.clear();
    // The launch checks run only inside the desktop app.
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  });

  afterEach(() => {
    cleanup();
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
    if (setupWizardStore.mode) setupWizardStore.close();
  });

  it('opens the full wizard on a first launch', async () => {
    launch({ completed: false, backfill: false });

    await waitFor(() => expect(mounted.props).toHaveLength(1));
    expect(last().identityOnly).toBe(false);
    expect(last().rerun).toBe(false);
    expect(mockInvoke).not.toHaveBeenCalledWith('should_prompt_identity_backfill');
  });

  it('opens the identity nudge alone on an onboarded install with a blank identity', async () => {
    launch({ completed: true, backfill: true });

    await waitFor(() => expect(mounted.props).toHaveLength(1));
    expect(last().identityOnly).toBe(true);
    expect(last().rerun).toBe(false);
  });

  it('opens nothing on an onboarded install with nothing to ask', async () => {
    launch({ completed: true, backfill: false });

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith('should_prompt_identity_backfill')
    );
    expect(mounted.props).toHaveLength(0);
  });

  it('opens the wizard as a re-run when Settings asks, and tells Settings when it closes', async () => {
    launch({ completed: true, backfill: false });
    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith('should_prompt_identity_backfill')
    );
    const onClosed = vi.fn();

    setupWizardStore.show('rerun', onClosed);
    flushSync();

    expect(mounted.props).toHaveLength(1);
    expect(last().rerun).toBe(true);
    expect(last().identityOnly).toBe(false);

    last().onClose();
    flushSync();

    expect(setupWizardStore.mode).toBeNull();
    expect(onClosed).toHaveBeenCalledTimes(1);
    // The shell writes nothing about setup on a close.
    expect(mockInvoke).not.toHaveBeenCalledWith('complete_onboarding', expect.anything());
  });

  it('leaves an open wizard as it is when asked to open another', async () => {
    launch({ completed: false, backfill: false });
    await waitFor(() => expect(mounted.props).toHaveLength(1));
    const onClosed = vi.fn();

    setupWizardStore.show('rerun', onClosed);
    flushSync();

    expect(setupWizardStore.mode).toBe('first-launch');
    expect(last().rerun).toBe(false);
    last().onClose();
    expect(onClosed).not.toHaveBeenCalled();
  });

  it('opens the wizard again after it was closed', async () => {
    launch({ completed: false, backfill: false });
    await waitFor(() => expect(mounted.props).toHaveLength(1));
    last().onClose();
    flushSync();

    setupWizardStore.show('rerun');
    flushSync();

    expect(mounted.props).toHaveLength(2);
    expect(last().rerun).toBe(true);
  });
});
