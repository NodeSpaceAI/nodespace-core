/**
 * Settings → Integrations shows whether a desktop client is connected and adds
 * or removes the connection.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

const mockInvoke = vi.fn();
import { mockTauriCore } from '../../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...args: unknown[]) => mockInvoke(...args) })
);

import IntegrationsSettings from '$lib/components/settings/sections/integrations-settings.svelte';
import type { DesktopClientStatus } from '$lib/types/desktop-client';

const CONFIG = '/Users/u/Library/Application Support/Claude/claude_desktop_config.json';

const CLAUDE: DesktopClientStatus = {
  client: 'claude-desktop',
  displayName: 'Claude Desktop',
  configPath: CONFIG,
  detected: true,
  connected: false,
  problem: null,
  offer: false
};

/** Commands backed by one client whose connection they change. */
function mockClient(initial: DesktopClientStatus) {
  let client = initial;
  mockInvoke.mockImplementation((cmd: string) => {
    if (cmd === 'get_integrations_status') {
      return Promise.resolve({ pathAlreadyConfigured: true, pathExportPresent: false });
    }
    if (cmd === 'get_skill_setup_status') {
      return Promise.resolve({
        success: false,
        agentsInstalled: [],
        agentsSkipped: [],
        cliOnPath: true,
        cliWarning: null,
        error: null
      });
    }
    if (cmd === 'detect_agents') return Promise.resolve({ agents: [], detectionFailed: false });
    if (cmd === 'get_desktop_clients') return Promise.resolve([client]);
    if (cmd === 'connect_desktop_client') client = { ...client, connected: true };
    if (cmd === 'disconnect_desktop_client') client = { ...client, connected: false };
    return Promise.resolve(undefined);
  });
}

describe('IntegrationsSettings desktop client', () => {
  beforeEach(() => mockInvoke.mockReset());

  it('shows the connection and adds and removes it', async () => {
    mockClient(CLAUDE);
    render(IntegrationsSettings);

    expect(await screen.findByText('Not connected')).toBeInTheDocument();
    expect(screen.getByText(CONFIG)).toBeInTheDocument();

    await fireEvent.click(screen.getByRole('button', { name: 'Connect' }));
    expect(await screen.findByText('Connected')).toBeInTheDocument();
    expect(mockInvoke).toHaveBeenCalledWith('connect_desktop_client', { client: 'claude-desktop' });

    await fireEvent.click(screen.getByRole('button', { name: 'Disconnect' }));
    await waitFor(() => expect(screen.getByText('Not connected')).toBeInTheDocument());
    expect(mockInvoke).toHaveBeenCalledWith('disconnect_desktop_client', {
      client: 'claude-desktop'
    });
  });

  it('offers no connection to a client that is not found', async () => {
    mockClient({ ...CLAUDE, detected: false });
    render(IntegrationsSettings);

    expect(await screen.findByText('Not found')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Connect' })).toBeDisabled();
  });

  it('shows no state when it cannot be read back after a change', async () => {
    mockClient(CLAUDE);
    const commands = mockInvoke.getMockImplementation()!;
    let changed = false;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'connect_desktop_client') changed = true;
      if (cmd === 'get_desktop_clients' && changed) return Promise.reject('installer failed');
      return commands(cmd);
    });
    render(IntegrationsSettings);

    await fireEvent.click(await screen.findByRole('button', { name: 'Connect' }));

    expect(await screen.findByText('Could not check desktop apps')).toBeInTheDocument();
    expect(screen.queryByText('Not connected')).not.toBeInTheDocument();
  });

  it('says why a config cannot be changed', async () => {
    mockClient({ ...CLAUDE, problem: 'could not parse the existing config' });
    render(IntegrationsSettings);

    expect(await screen.findByText('Config unreadable')).toBeInTheDocument();
    expect(screen.getByText('could not parse the existing config')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Connect' })).toBeDisabled();
  });
});
