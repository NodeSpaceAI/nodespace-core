/**
 * First-launch setup asks before NodeSpace writes into a desktop client's
 * config: it names the client and the file, writes only on a yes, remembers a
 * no, and asks nothing when there is no client to ask about.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, fireEvent, waitFor } from '@testing-library/svelte';

const mockInvoke = vi.fn();
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...args: unknown[]) => mockInvoke(...args) })
);

import OnboardingWizard from '$lib/components/onboarding/onboarding-wizard.svelte';
import type { DesktopClientStatus } from '$lib/types/desktop-client';

const CONFIG = '/Users/u/Library/Application Support/Claude/claude_desktop_config.json';

const CLAUDE: DesktopClientStatus = {
  client: 'claude-desktop',
  displayName: 'Claude Desktop',
  configPath: CONFIG,
  detected: true,
  connected: false,
  command: null,
  foreignCommand: false,
  problem: null,
  offer: true
};

function mockCommands(clients: DesktopClientStatus[], connect: () => Promise<void> = async () => {}) {
  mockInvoke.mockImplementation((cmd: string) => {
    if (cmd === 'check_onboarding_status') {
      return Promise.resolve({
        completed: false,
        pathConfigured: false,
        skillConfigured: false,
        pathAlreadyConfigured: true
      });
    }
    if (cmd === 'detect_agents') return Promise.resolve({ agents: [], detectionFailed: false });
    if (cmd === 'get_desktop_clients') return Promise.resolve(clients);
    if (cmd === 'connect_desktop_client') return connect();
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

/** Render the wizard and leave the PATH step, once detection has answered. */
async function renderPastPath() {
  const view = render(OnboardingWizard, { props: { open: true, onClose: vi.fn() } });
  await waitFor(() => expect(button(view.container, 'Next').disabled).toBe(false));
  await fireEvent.click(button(view.container, 'Next'));
  return view;
}

const title = (root: HTMLElement) => root.querySelector('h2')?.textContent?.trim();
const calls = () => mockInvoke.mock.calls.map(([cmd]) => cmd as string);

describe('OnboardingWizard desktop client step', () => {
  beforeEach(() => mockInvoke.mockReset());

  it('asks before writing, naming the client and the file it changes', async () => {
    mockCommands([CLAUDE]);
    const { container } = await renderPastPath();

    expect(title(container)).toBe('Connect Claude Desktop to NodeSpace?');
    expect(container.querySelector('.file-list')?.textContent).toContain(CONFIG);
    expect(calls()).not.toContain('connect_desktop_client');
  });

  it('starts the question on neither answer, so a repeated Enter cannot say yes', async () => {
    mockCommands([CLAUDE]);
    const { container } = await renderPastPath();

    await waitFor(() =>
      expect(document.activeElement).toBe(container.querySelector('[role="dialog"]'))
    );
  });

  it.each([
    ['a text field', (root: HTMLElement) => root.querySelector<HTMLElement>('#identity-email')!],
    ['the Skip button', (root: HTMLElement) => button(root, 'Skip')]
  ])('leaves focus on %s of the identity step when detection answers', async (_name, pick) => {
    let answer: (clients: DesktopClientStatus[]) => void = () => {};
    mockCommands([]);
    const base = mockInvoke.getMockImplementation()!;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === 'get_desktop_clients') {
        return new Promise<DesktopClientStatus[]>((resolve) => (answer = resolve));
      }
      if (cmd === 'get_local_identity') {
        return Promise.resolve({
          nodeId: 'p',
          firstName: '',
          lastName: '',
          email: '',
          isBlank: true
        });
      }
      if (cmd === 'get_identity_prefill') return Promise.resolve({ name: null, email: null });
      return base(cmd);
    });
    const { container } = render(OnboardingWizard, { props: { open: true, onClose: vi.fn() } });
    await waitFor(() => expect(container.querySelector('#identity-email')).toBeTruthy());
    const chosen = pick(container);
    chosen.focus();

    answer([CLAUDE]);

    // The desktop step's dot shows the answer has been taken in.
    await waitFor(() => expect(container.querySelectorAll('.step-dot')).toHaveLength(4));
    expect(document.activeElement).toBe(chosen);
  });

  it('moves on without asking when detection never answers', async () => {
    vi.useFakeTimers();
    try {
      mockCommands([]);
      const base = mockInvoke.getMockImplementation()!;
      mockInvoke.mockImplementation((cmd: string) =>
        cmd === 'get_desktop_clients' ? new Promise(() => {}) : base(cmd)
      );
      const { container } = render(OnboardingWizard, { props: { open: true, onClose: vi.fn() } });
      await vi.advanceTimersByTimeAsync(0);
      expect(button(container, 'Next').disabled).toBe(true);

      await vi.advanceTimersByTimeAsync(15_000);

      expect(button(container, 'Next').disabled).toBe(false);
      await fireEvent.click(button(container, 'Next'));
      expect(title(container)).toBe("You're all set!");
    } finally {
      vi.useRealTimers();
    }
  });

  describe('when detection answers after the deadline', () => {
    let answer: (clients: DesktopClientStatus[]) => void = () => {};

    /** Render with a desktop probe that answers only when told to, past its deadline. */
    async function renderPastDeadline() {
      mockCommands([]);
      const base = mockInvoke.getMockImplementation()!;
      mockInvoke.mockImplementation((cmd: string) =>
        cmd === 'get_desktop_clients'
          ? new Promise<DesktopClientStatus[]>((resolve) => (answer = resolve))
          : base(cmd)
      );
      const view = render(OnboardingWizard, { props: { open: true, onClose: vi.fn() } });
      await vi.advanceTimersByTimeAsync(15_000);
      expect(button(view.container, 'Next').disabled).toBe(false);
      return view;
    }

    beforeEach(() => vi.useFakeTimers());
    afterEach(() => vi.useRealTimers());

    it('still asks when the answer comes before the summary', async () => {
      const { container } = await renderPastDeadline();

      answer([CLAUDE]);
      await vi.advanceTimersByTimeAsync(0);
      await fireEvent.click(button(container, 'Next'));

      expect(title(container)).toBe('Connect Claude Desktop to NodeSpace?');
    });

    it('says on the summary that it is still checking, and where to connect later', async () => {
      const { container } = await renderPastDeadline();
      await fireEvent.click(button(container, 'Next'));
      expect(title(container)).toBe("You're all set!");

      const summary = () => container.querySelector('.summary-list')?.textContent ?? '';
      expect(summary()).toContain('Desktop chat apps');
      expect(summary()).toContain('still checking');
      const dots = container.querySelectorAll('.step-dot').length;

      answer([CLAUDE]);
      await vi.advanceTimersByTimeAsync(0);

      expect(summary()).not.toContain('still checking');
      expect(summary()).toContain('Claude Desktop');
      expect(summary()).toContain('found after setup moved on');
      expect(summary()).toContain('Settings');
      // A question that was never asked gets no step of its own.
      expect(container.querySelectorAll('.step-dot')).toHaveLength(dots);
      expect(title(container)).toBe("You're all set!");
      expect(calls()).not.toContain('connect_desktop_client');
    });

    it('drops the note when the late answer finds nothing to ask about', async () => {
      const { container } = await renderPastDeadline();
      await fireEvent.click(button(container, 'Next'));

      answer([{ ...CLAUDE, offer: false }]);
      await vi.advanceTimersByTimeAsync(0);

      expect(container.querySelector('.summary-list')?.textContent).not.toContain('Desktop chat');
    });
  });

  it('writes the entry on a yes', async () => {
    mockCommands([CLAUDE]);
    const { container } = await renderPastPath();

    await fireEvent.click(button(container, 'Connect'));

    await waitFor(() =>
      expect(container.querySelector('.success-banner')?.textContent).toContain('Connected')
    );
    expect(mockInvoke).toHaveBeenCalledWith('connect_desktop_client', { client: 'claude-desktop' });
    expect(calls()).not.toContain('decline_desktop_clients');
  });

  it('writes nothing on a no, and saves the answer at once', async () => {
    mockCommands([CLAUDE]);
    const { container } = await renderPastPath();

    await fireEvent.click(button(container, "Don't connect"));

    await waitFor(() => expect(title(container)).toBe("You're all set!"));
    expect(calls()).toContain('decline_desktop_clients');
    expect(calls()).not.toContain('connect_desktop_client');
    // Saved on the answer, not when setup is finished.
    expect(calls()).not.toContain('complete_onboarding');
  });

  it('stays on the step and shows why when the config cannot be written', async () => {
    mockCommands([CLAUDE], () => Promise.reject('could not parse the existing config'));
    const { container } = await renderPastPath();

    await fireEvent.click(button(container, 'Connect'));

    await waitFor(() =>
      expect(container.querySelector('.error-banner')?.textContent).toContain('could not parse')
    );
    expect(title(container)).toBe('Connect Claude Desktop to NodeSpace?');
  });

  it.each([
    ['no desktop client is present', { ...CLAUDE, detected: false, offer: false }],
    ['the client is already connected', { ...CLAUDE, connected: true, offer: false }],
    ['the user said no before', { ...CLAUDE, offer: false }]
  ])('asks nothing when %s', async (_case, client) => {
    mockCommands([client]);
    const { container } = await renderPastPath();

    expect(title(container)).toBe("You're all set!");
    expect(calls()).not.toContain('connect_desktop_client');
  });

  it('does not let setup move past the question before detection has answered', async () => {
    let answer: (clients: DesktopClientStatus[]) => void = () => {};
    mockCommands([]);
    const base = mockInvoke.getMockImplementation()!;
    mockInvoke.mockImplementation((cmd: string) =>
      cmd === 'get_desktop_clients'
        ? new Promise<DesktopClientStatus[]>((resolve) => (answer = resolve))
        : base(cmd)
    );
    const { container } = render(OnboardingWizard, { props: { open: true, onClose: vi.fn() } });
    await waitFor(() => expect(button(container, 'Next')).toBeTruthy());
    expect(button(container, 'Next').disabled).toBe(true);

    answer([CLAUDE]);

    await waitFor(() => expect(button(container, 'Next').disabled).toBe(false));
    await fireEvent.click(button(container, 'Next'));
    expect(title(container)).toBe('Connect Claude Desktop to NodeSpace?');
  });
});
