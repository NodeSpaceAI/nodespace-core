/**
 * Setup run again from Settings asks about everything the machine could use:
 * it reads the PATH as it stands now, says so for the skill and a desktop
 * client that are already set up, asks again about a client declined before,
 * and keeps setup recorded as completed whether it is finished or closed.
 */
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { render, fireEvent, waitFor } from '@testing-library/svelte';

const mockInvoke = vi.fn();
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...args: unknown[]) => mockInvoke(...args) })
);

import OnboardingWizard from '$lib/components/onboarding/onboarding-wizard.svelte';
import type { DesktopClientStatus } from '$lib/types/desktop-client';

const CLAUDE: DesktopClientStatus = {
  client: 'claude-desktop',
  displayName: 'Claude Desktop',
  configPath: '/Users/u/Library/Application Support/Claude/claude_desktop_config.json',
  detected: true,
  connected: false,
  command: null,
  foreignCommand: false,
  problem: null,
  offer: true
};

// Declined earlier: installed and not connected, but no longer offered.
const DECLINED: DesktopClientStatus = { ...CLAUDE, offer: false };
const CONNECTED: DesktopClientStatus = { ...CLAUDE, connected: true, offer: false };

interface Machine {
  /** `nodespace` resolves on the PATH right now. */
  onPath?: boolean;
  /** The integration flags saved in config.json. */
  saved?: { pathConfigured: boolean; skillConfigured: boolean };
  agents?: string[];
  skillInstalledInto?: string[];
  clients?: DesktopClientStatus[];
}

/** The commands as a machine whose setup was completed answers them. */
function mockMachine({
  onPath = false,
  saved = { pathConfigured: false, skillConfigured: false },
  agents = [],
  skillInstalledInto = [],
  clients = []
}: Machine) {
  mockInvoke.mockImplementation((cmd: string) => {
    // With setup completed, this command no longer probes the PATH.
    if (cmd === 'check_onboarding_status') {
      return Promise.resolve({ completed: true, ...saved, pathAlreadyConfigured: false });
    }
    if (cmd === 'get_integrations_status') {
      return Promise.resolve({
        completed: true,
        ...saved,
        pathAlreadyConfigured: onPath,
        pathExportPresent: onPath
      });
    }
    if (cmd === 'detect_agents') return Promise.resolve({ agents, detectionFailed: false });
    if (cmd === 'get_skill_setup_status') {
      return Promise.resolve({
        success: skillInstalledInto.length > 0,
        agentsInstalled: skillInstalledInto,
        agentsSkipped: [],
        cliOnPath: onPath,
        cliWarning: null,
        error: null,
        failureIsNew: false
      });
    }
    if (cmd === 'get_desktop_clients') return Promise.resolve(clients);
    if (cmd === 'get_local_identity') {
      return Promise.resolve({ nodeId: 'p', firstName: 'A', lastName: 'B', email: '', isBlank: false });
    }
    return Promise.resolve();
  });
}

function button(root: HTMLElement, text: string) {
  const found = Array.from(root.querySelectorAll('button')).find(
    (b) => b.textContent?.trim() === text
  );
  if (!found) throw new Error(`button "${text}" not found`);
  return found;
}

const hasButton = (root: HTMLElement, text: string) =>
  Array.from(root.querySelectorAll('button')).some((b) => b.textContent?.trim() === text);
const title = (root: HTMLElement) => root.querySelector('h2')?.textContent?.trim();
const text = (root: HTMLElement) => root.textContent?.replace(/\s+/g, ' ') ?? '';
const calls = (cmd: string) => mockInvoke.mock.calls.filter(([c]) => c === cmd);

function renderRerun(onClose = vi.fn()) {
  return render(OnboardingWizard, { props: { open: true, rerun: true, onClose } });
}

/** Wait for the probes, then move past the current step with Next. */
async function next(root: HTMLElement) {
  await waitFor(() => expect(button(root, 'Next').disabled).toBe(false));
  await fireEvent.click(button(root, 'Next'));
}

describe('OnboardingWizard run again from Settings', () => {
  beforeEach(() => mockInvoke.mockReset());

  it('reads the PATH as it stands now and says it is already configured', async () => {
    mockMachine({ onPath: true });
    const { container } = renderRerun();

    await waitFor(() => expect(text(container)).toContain('Already configured'));
    expect(title(container)).toBe('Add NodeSpace to your terminal?');
    expect(hasButton(container, 'Add to PATH')).toBe(false);
  });

  it('says the skill is already installed instead of asking again', async () => {
    mockMachine({ onPath: true, agents: ['claude-code'], skillInstalledInto: ['claude-code'] });
    const { container } = renderRerun();
    await next(container);

    expect(title(container)).toBe('Add NodeSpace to Claude Code?');
    await waitFor(() =>
      expect(text(container)).toContain('Already configured — the skill is installed into Claude Code')
    );
    expect(hasButton(container, 'Add Skill')).toBe(false);
  });

  it('asks about the skill when a detected agent is still without it', async () => {
    mockMachine({
      onPath: true,
      agents: ['claude-code', 'codex'],
      skillInstalledInto: ['claude-code']
    });
    const { container } = renderRerun();
    await next(container);

    expect(text(container)).toContain('Already installed into Claude Code.');
    expect(hasButton(container, 'Add Skill')).toBe(true);
  });

  it('asks about a desktop client the user declined before', async () => {
    mockMachine({ onPath: true, clients: [DECLINED] });
    const { container } = renderRerun();
    await next(container);

    expect(title(container)).toBe('Connect Claude Desktop to NodeSpace?');
    expect(hasButton(container, 'Connect')).toBe(true);
  });

  it('says a desktop client that is already connected is connected', async () => {
    mockMachine({ onPath: true, clients: [CONNECTED] });
    const { container } = renderRerun();
    await next(container);

    expect(text(container)).toContain('Already configured — Claude Desktop is connected.');
    expect(hasButton(container, 'Connect')).toBe(false);
    // Nothing to say yes to, so Enter moves on.
    await waitFor(() => expect(document.activeElement).toBe(button(container, 'Next')));
    await next(container);
    expect(text(container)).toContain('Claude Desktop (already connected)');
  });

  // The backend keeps a saved flag that this run did not set (see
  // `completing_setup_keeps_the_flags_already_saved` in onboarding.rs).
  it('records setup as completed, with what this run set up, when finishing', async () => {
    mockMachine({
      onPath: true,
      saved: { pathConfigured: true, skillConfigured: true },
      agents: ['claude-code'],
      skillInstalledInto: ['claude-code']
    });
    const onClose = vi.fn();
    const { container } = renderRerun(onClose);
    await next(container);
    await next(container);

    await fireEvent.click(button(container, 'Open NodeSpace'));

    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(calls('complete_onboarding')).toEqual([
      [
        'complete_onboarding',
        { pathConfigured: false, skillConfigured: false, identitySkipped: false }
      ]
    ]);
  });

  it('writes nothing about setup when closed before finishing', async () => {
    mockMachine({ onPath: true, clients: [DECLINED] });
    const onClose = vi.fn();
    const { container } = renderRerun(onClose);
    await next(container);

    await fireEvent.click(container.querySelector<HTMLElement>('.close-button')!);

    expect(onClose).toHaveBeenCalledTimes(1);
    expect(calls('complete_onboarding')).toHaveLength(0);
    expect(calls('decline_desktop_clients')).toHaveLength(0);
  });
});

describe('OnboardingWizard on a first launch', () => {
  beforeEach(() => mockInvoke.mockReset());

  it('still leaves out a desktop client the user declined', async () => {
    mockMachine({ onPath: false, clients: [DECLINED] });
    const base = mockInvoke.getMockImplementation()!;
    mockInvoke.mockImplementation((cmd: string) =>
      cmd === 'check_onboarding_status'
        ? Promise.resolve({
            completed: false,
            pathConfigured: false,
            skillConfigured: false,
            pathAlreadyConfigured: true
          })
        : base(cmd)
    );
    const { container } = render(OnboardingWizard, { props: { open: true, onClose: vi.fn() } });
    await next(container);

    expect(title(container)).toBe("You're all set!");
    expect(calls('get_integrations_status')).toHaveLength(0);
    expect(calls('get_skill_setup_status')).toHaveLength(0);
  });
});
