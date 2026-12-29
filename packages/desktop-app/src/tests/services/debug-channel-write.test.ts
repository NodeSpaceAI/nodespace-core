/**
 * The debug channel's write path.
 *
 * The product skips every write under Vitest, so these tests load a fresh copy of
 * the module with that guard switched off and the Tauri bridge replaced, then
 * observe what is sent over the bridge.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { mockTauriCore } from '../helpers/mock-tauri-core';

const mockInvoke = vi.fn();

type DebugChannel = typeof import('$lib/services/debug-channel');

async function loadChannel(): Promise<DebugChannel> {
  vi.resetModules();
  vi.doMock('$lib/utils/is-vitest', () => ({ isVitest: false }));
  // Built before the mock is registered so that every import gets the same module
  // at once (an async factory hands a second concurrent import nothing).
  const tauriCore = await mockTauriCore({ invoke: (...args: unknown[]) => mockInvoke(...args) });
  vi.doMock('@tauri-apps/api/core', () => tauriCore);
  return import('$lib/services/debug-channel');
}

/** The lines the channel wrote, parsed back from the `frontend_log` calls. */
function writtenEvents(): Record<string, unknown>[] {
  // The logger, loaded with the module, also writes its own start-up event.
  return allWrittenEvents().filter((event) => !String(event.message).startsWith('[logger]'));
}

function allWrittenEvents(): Record<string, unknown>[] {
  return mockInvoke.mock.calls
    .filter(([command]) => command === 'frontend_log')
    .map(([, args]) => JSON.parse((args as { line: string }).line));
}

function probeAnswers(enabled: boolean | Error): void {
  mockInvoke.mockImplementation(async (command: string) => {
    if (command === 'frontend_log_enabled') {
      if (enabled instanceof Error) throw enabled;
      return enabled;
    }
    return undefined;
  });
}

describe('debug-channel write path', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
  });

  it('reports disabled until the probe has answered, then enabled', async () => {
    probeAnswers(true);
    const channel = await loadChannel();

    expect(channel.isChannelEnabledSync()).toBe(false);
    expect(await channel.isChannelEnabled()).toBe(true);
    expect(channel.isChannelEnabledSync()).toBe(true);
  });

  it('asks the daemon once however many writes and checks follow', async () => {
    probeAnswers(true);
    const channel = await loadChannel();
    const timestamp = '2026-01-01T00:00:00.000Z';

    channel.debugChannelWrite({ kind: 'console', timestamp, level: 'info', message: 'a' });
    await vi.waitFor(() => expect(writtenEvents()).toHaveLength(1));
    channel.debugChannelWrite({ kind: 'console', timestamp, level: 'info', message: 'b' });
    await vi.waitFor(() => expect(writtenEvents()).toHaveLength(2));
    expect(await channel.isChannelEnabled()).toBe(true);

    const probes = mockInvoke.mock.calls.filter(([c]) => c === 'frontend_log_enabled');
    expect(probes).toHaveLength(1);
  });

  it('writes an event as one JSON line equal to the event when the channel is on', async () => {
    probeAnswers(true);
    const channel = await loadChannel();
    const event = {
      kind: 'invoke' as const,
      timestamp: '2026-01-01T00:00:00.000Z',
      method: 'createNode',
      args: ['a'],
      durationMs: 12,
      status: 'success' as const,
      result: { id: '1' }
    };

    channel.debugChannelWrite(event);

    await vi.waitFor(() => expect(writtenEvents()).toHaveLength(1));
    expect(writtenEvents()[0]).toEqual(event);
    const sent = mockInvoke.mock.calls.find(([c]) => c === 'frontend_log');
    expect((sent?.[1] as { line: string }).line).not.toContain('\n');
  });

  it('writes nothing when the probe says the channel is off', async () => {
    probeAnswers(false);
    const channel = await loadChannel();

    channel.debugChannelWrite({
      kind: 'console',
      timestamp: '2026-01-01T00:00:00.000Z',
      level: 'info',
      message: 'ignored'
    });
    await channel.isChannelEnabled();
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(writtenEvents()).toEqual([]);
    expect(channel.isChannelEnabledSync()).toBe(false);
  });

  it('treats a failing probe as off and does not throw', async () => {
    probeAnswers(new Error('no bridge'));
    const channel = await loadChannel();

    expect(await channel.isChannelEnabled()).toBe(false);
    expect(() =>
      channel.debugChannelWrite({
        kind: 'console',
        timestamp: '2026-01-01T00:00:00.000Z',
        level: 'info',
        message: 'ignored'
      })
    ).not.toThrow();
    expect(writtenEvents()).toEqual([]);
  });

  it('swallows a failing write so the caller never sees it', async () => {
    mockInvoke.mockImplementation(async (command: string) => {
      if (command === 'frontend_log_enabled') return true;
      throw new Error('disk full');
    });
    const channel = await loadChannel();

    expect(() =>
      channel.debugChannelWrite({
        kind: 'console',
        timestamp: '2026-01-01T00:00:00.000Z',
        level: 'error',
        message: 'm'
      })
    ).not.toThrow();
    await vi.waitFor(() =>
      expect(mockInvoke.mock.calls.some(([c]) => c === 'frontend_log')).toBe(true)
    );
  });

  it('captureDomSnapshot writes the page markup as a dom_snapshot event', async () => {
    probeAnswers(true);
    const channel = await loadChannel();
    document.body.innerHTML = '<p id="marker">visible text</p>';

    channel.captureDomSnapshot();

    await vi.waitFor(() => expect(writtenEvents()).toHaveLength(1));
    const [event] = writtenEvents();
    expect(event.kind).toBe('dom_snapshot');
    expect(event.html).toContain('<p id="marker">visible text</p>');
    document.body.innerHTML = '';
  });

  it('captureStoreDump writes the collected stores as a store_dump event', async () => {
    probeAnswers(true);
    const channel = await loadChannel();

    await channel.captureStoreDump();

    await vi.waitFor(() => expect(writtenEvents()).toHaveLength(1));
    const [event] = writtenEvents();
    expect(event.kind).toBe('store_dump');
    expect(event.stores).toHaveProperty('extensions');
    expect(event.stores).toHaveProperty('sharedNodeStore');
  });
});
