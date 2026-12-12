/**
 * The live ACP session source: it follows the daemon's state stream, and its
 * controls call the daemon for the chat it was made for.
 */

import { describe, it, expect, vi, beforeEach } from 'vitest';

const mockInvoke = vi.fn();
vi.mock('@tauri-apps/api/core', async () => {
  const { mockTauriCore, MockChannel } = await import('../helpers/mock-tauri-core');
  return mockTauriCore({
    invoke: (...args: unknown[]) => mockInvoke(...args),
    Channel: MockChannel
  });
});

import { AcpLiveSession } from '$lib/services/acp-live-session.svelte';
import type { AcpStateMessage, AcpSessionState } from '$lib/services/tauri-commands';

type Sink = { onmessage: (message: AcpStateMessage) => void };

/** Answers each command as the daemon would; keeps the last state channel. */
function daemon(): { channel: () => Sink; calls: () => Array<[string, unknown]> } {
  let channel: Sink | null = null;
  mockInvoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
    if (command === 'stream_acp_session') {
      channel = args.onState as Sink;
      return 'stream-1';
    }
    if (command === 'start_acp_session')
      return { sessionId: 's-1', workingDir: '/w', resumed: false };
    return undefined;
  });
  return {
    channel: () => {
      if (!channel) throw new Error('no state stream was opened');
      return channel;
    },
    calls: () => mockInvoke.mock.calls.map(([command, args]) => [command as string, args])
  };
}

const RUNNING: AcpSessionState = {
  running: true,
  turnRunning: true,
  pendingPermission: {
    requestId: '18446744073709551615',
    toolCallId: 't1',
    toolTitle: 'Run ls',
    toolKind: 'execute',
    options: [
      { optionId: 'once', name: 'Allow once', kind: 'allow_once' },
      { optionId: 'no', name: 'Deny', kind: 'reject_once' }
    ]
  },
  usage: { used: 3, size: 9 },
  error: null
};

describe('AcpLiveSession', () => {
  beforeEach(() => mockInvoke.mockReset());

  it('shows the state the daemon streams, and clears it when the stream closes', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => false);
    await session.attach();
    d.channel().onmessage({ kind: 'state', state: RUNNING });
    expect(session.running).toBe(true);
    expect(session.turnRunning).toBe(true);
    expect(session.usage).toEqual({ used: 3, size: 9 });
    expect(session.pendingPermission?.requestId).toBe('18446744073709551615');
    expect(session.pendingPermission?.options.map((o) => o.kind)).toEqual([
      'allow_once',
      'reject_once'
    ]);

    d.channel().onmessage({ kind: 'closed' });
    expect(session.running).toBe(false);
    expect(session.pendingPermission).toBeNull();
  });

  it('a turn the stream reports ended before the prompt call returns is not left running', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => false);
    await session.attach();
    d.channel().onmessage({
      kind: 'state',
      state: { ...RUNNING, turnRunning: false, pendingPermission: null }
    });
    const answer = mockInvoke.getMockImplementation()!;
    mockInvoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
      if (command === 'send_acp_prompt') {
        // The turn starts and ends before the daemon's answer reaches the app.
        d.channel().onmessage({ kind: 'state', state: { ...RUNNING, pendingPermission: null } });
        d.channel().onmessage({
          kind: 'state',
          state: { ...RUNNING, turnRunning: false, pendingPermission: null }
        });
        return undefined;
      }
      return answer(command, args);
    });
    await session.sendPrompt('hi');
    expect(session.turnRunning).toBe(false);
  });

  it('a refused prompt does not leave the turn running', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => false);
    await session.attach();
    d.channel().onmessage({
      kind: 'state',
      state: { ...RUNNING, turnRunning: false, pendingPermission: null }
    });
    const answer = mockInvoke.getMockImplementation()!;
    mockInvoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
      if (command === 'send_acp_prompt') throw new Error('the session has ended');
      return answer(command, args);
    });
    await expect(session.sendPrompt('hi')).rejects.toThrow();
    expect(session.turnRunning).toBe(false);
  });

  it('leaves why a session ended to the stored message, so it is shown once', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => false);
    await session.attach();
    d.channel().onmessage({
      kind: 'state',
      state: {
        ...RUNNING,
        running: false,
        turnRunning: false,
        pendingPermission: null,
        error: 'The session ended: x'
      }
    });
    expect(session.running).toBe(false);
    expect(session.error).toBeNull();
  });

  it('answers with the chosen option, and with none to cancel', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => false);
    await session.attach();
    d.channel().onmessage({ kind: 'state', state: RUNNING });
    await session.answerPermission('18446744073709551615', { selected: 'once' });
    await session.answerPermission('7', 'cancelled');
    expect(d.calls()).toContainEqual([
      'answer_acp_permission',
      { nodeId: 'chat-1', requestId: '18446744073709551615', optionId: 'once' }
    ]);
    expect(d.calls()).toContainEqual([
      'answer_acp_permission',
      { nodeId: 'chat-1', requestId: '7', optionId: null }
    ]);
    expect(session.pendingPermission).toBeNull();
  });

  it('starts a session before the first prompt when none runs, reopening a stored one', async () => {
    const d = daemon();
    const fresh = new AcpLiveSession('chat-1', () => false);
    await fresh.sendPrompt('hi');
    const stored = new AcpLiveSession('chat-2', () => true);
    await stored.sendPrompt('again');
    const commands = d.calls();
    expect(commands).toContainEqual([
      'start_acp_session',
      { input: { nodeId: 'chat-1', resume: false } }
    ]);
    expect(commands).toContainEqual([
      'start_acp_session',
      { input: { nodeId: 'chat-2', resume: true } }
    ]);
    const startAt = commands.findIndex(([c]) => c === 'start_acp_session');
    const promptAt = commands.findIndex(([c]) => c === 'send_acp_prompt');
    expect(startAt).toBeLessThan(promptAt);
    expect(commands).toContainEqual(['send_acp_prompt', { nodeId: 'chat-1', text: 'hi' }]);
  });

  it('sends a prompt to a running session without starting another', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => true);
    await session.attach();
    d.channel().onmessage({ kind: 'state', state: { ...RUNNING, turnRunning: false } });
    await session.sendPrompt('hi');
    expect(d.calls().some(([c]) => c === 'start_acp_session')).toBe(false);
    expect(session.turnRunning).toBe(true);
  });

  it('shows why a start was refused', async () => {
    mockInvoke.mockImplementation(async (command: string) => {
      if (command === 'start_acp_session') {
        throw {
          message: 'OpenCode is not logged in: run `opencode auth login` in a terminal first',
          code: 'AGENT_NOT_READY'
        };
      }
      return 'stream-1';
    });
    const session = new AcpLiveSession('chat-1', () => false);
    await expect(session.startSession()).rejects.toBeDefined();
    expect(session.error).toContain('opencode auth login');
    expect(session.starting).toBe(false);
  });

  it('resumes, ends and cancels the chat it was made for', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => true);
    await session.resumeSession();
    await session.cancelTurn();
    await session.endSession();
    expect(d.calls()).toContainEqual([
      'start_acp_session',
      { input: { nodeId: 'chat-1', resume: true } }
    ]);
    expect(d.calls()).toContainEqual(['cancel_acp_turn', { nodeId: 'chat-1' }]);
    expect(d.calls()).toContainEqual(['end_acp_session', { nodeId: 'chat-1' }]);
  });

  it('stops following the stream when disposed', async () => {
    const d = daemon();
    const session = new AcpLiveSession('chat-1', () => false);
    await session.attach();
    session.dispose();
    expect(d.calls()).toContainEqual(['stop_acp_state_stream', { streamId: 'stream-1' }]);
  });
});
