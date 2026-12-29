/**
 * TaskAcpChatButton: starts an ACP chat for a task with a chosen agent. A click
 * makes a chat linked to the task and shows it beside the task's page; an agent
 * that is not ready cannot be chosen, and a failure is reported through `error`.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent } from '@testing-library/svelte';
import { tick } from 'svelte';

import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

const mockCheckAgents = vi.fn();
vi.mock('$lib/services/tauri-commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('$lib/services/tauri-commands')>()),
  acpCheckAgents: () => mockCheckAgents()
}));

import TaskAcpChatButton from '$lib/components/chat/task-acp-chat-button.svelte';
import { backendAdapter } from '$lib/services/backend-adapter';
import { getNavigationService } from '$lib/services/navigation-service';
import { aiChatsData } from '$lib/stores/ai-chats.svelte';

import { buildNode } from '../helpers/builders';

const chat = buildNode({ id: 'chat-1', nodeType: 'ai-chat-acp' });

const AGENTS = [
  {
    agent: 'antigravity',
    name: 'Antigravity',
    programFound: false,
    loginFound: false,
    notReady: 'not installed'
  },
  { agent: 'opencode', name: 'OpenCode', programFound: true, loginFound: true, notReady: null }
];

describe('TaskAcpChatButton', () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    mockCheckAgents.mockReset();
    aiChatsData.createError = '';
  });

  it('opens an ACP chat for the task with the ready agent, beside the task', async () => {
    mockCheckAgents.mockResolvedValue(AGENTS);
    vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(buildNode({ content: 'Fix it' }));
    const create = vi.spyOn(aiChatsData, 'createAcpChatForTask').mockResolvedValue(chat);
    const navigate = vi
      .spyOn(getNavigationService(), 'navigateToNodeInOtherPane')
      .mockResolvedValue();
    const { findByRole } = render(TaskAcpChatButton, { nodeId: 'task-1' });

    await fireEvent.click(await findByRole('button', { name: 'Chat about this task' }));
    await tick();

    expect(create).toHaveBeenCalledWith('task-1', 'opencode', 'Fix it');
    expect(navigate).toHaveBeenCalledWith('chat-1');
  });

  it('offers an agent that is not ready as unavailable', async () => {
    mockCheckAgents.mockResolvedValue(AGENTS);
    const { findByRole } = render(TaskAcpChatButton, { nodeId: 'task-1' });

    const select = (await findByRole('combobox', {
      name: 'Agent for the chat'
    })) as HTMLSelectElement;
    const options = Array.from(select.options);
    expect(options.find((o) => o.value === 'antigravity')?.disabled).toBe(true);
    expect(select.value).toBe('opencode');
  });

  it('opens nothing when the chat could not be created', async () => {
    mockCheckAgents.mockResolvedValue(AGENTS);
    vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(buildNode({ content: 'Fix it' }));
    vi.spyOn(aiChatsData, 'createAcpChatForTask').mockImplementation(async () => {
      aiChatsData.createError = 'no such task';
      return null;
    });
    const navigate = vi
      .spyOn(getNavigationService(), 'navigateToNodeInOtherPane')
      .mockResolvedValue();
    const { findByRole } = render(TaskAcpChatButton, { nodeId: 'task-1' });

    await fireEvent.click(await findByRole('button', { name: 'Chat about this task' }));
    await tick();

    expect(navigate).not.toHaveBeenCalled();
  });

  it('shows nothing when no agents are found', async () => {
    mockCheckAgents.mockResolvedValue([]);
    const { container } = render(TaskAcpChatButton, { nodeId: 'task-1' });
    await tick();
    expect(container.querySelector('button')).toBeNull();
  });
});
