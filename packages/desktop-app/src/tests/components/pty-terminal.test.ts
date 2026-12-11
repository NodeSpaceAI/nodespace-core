/**
 * pty-terminal — raw-byte IPC channel streaming, resize debouncing, WebGL
 * rendering with DOM fallback, and link handling.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import { mockTauriCore, MockChannel } from '../helpers/mock-tauri-core';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

const mockEventListen = vi.fn().mockResolvedValue(() => {});
vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockEventListen(...args)
}));

const mockPtyWriteInput = vi.fn().mockResolvedValue(0);
const mockPtyResizeTerminal = vi.fn().mockResolvedValue(undefined);
const mockPtyStreamOutput = vi.fn();
const mockPtyStopStreamOutput = vi.fn().mockResolvedValue(undefined);
vi.mock('$lib/services/tauri-commands', () => ({
  ptyWriteInput: (...args: unknown[]) => mockPtyWriteInput(...args),
  ptyResizeTerminal: (...args: unknown[]) => mockPtyResizeTerminal(...args),
  ptyStreamOutput: (...args: unknown[]) => mockPtyStreamOutput(...args),
  ptyStopStreamOutput: (...args: unknown[]) => mockPtyStopStreamOutput(...args)
}));

const terminalWrite = vi.fn();
const terminalWriteln = vi.fn();
const terminalLoadAddon = vi.fn();
const registerLinkProvider = vi.fn();
let terminalOptions: { linkHandler?: { allowNonHttpProtocols?: boolean } } = {};
let activeTerminal: { cols: number; rows: number } | null = null;
function setActiveTerminal(instance: { cols: number; rows: number }): void {
  activeTerminal = instance;
}
let nextCols = 80;
let nextRows = 24;

vi.mock('@xterm/xterm', () => ({
  Terminal: class {
    constructor(options: typeof terminalOptions) {
      terminalOptions = options;
      setActiveTerminal(this);
    }
    cols = 80;
    rows = 24;
    write = terminalWrite;
    writeln = terminalWriteln;
    loadAddon = terminalLoadAddon;
    open = vi.fn();
    onData = vi.fn();
    dispose = vi.fn();
    registerLinkProvider = registerLinkProvider;
    buffer = { active: { getLine: vi.fn() } };
  }
}));

vi.mock('$lib/services/open-node-link', () => ({ openNodeLink: vi.fn() }));

const mockFit = vi.fn(() => {
  if (activeTerminal) {
    activeTerminal.cols = nextCols;
    activeTerminal.rows = nextRows;
  }
});
vi.mock('@xterm/addon-fit', () => ({
  FitAddon: class {
    fit = mockFit;
  }
}));

interface MockWebglAddonInstance {
  dispose: ReturnType<typeof vi.fn>;
  fireContextLoss: () => void;
}
let lastWebglAddon: MockWebglAddonInstance | null = null;
function setLastWebglAddon(instance: MockWebglAddonInstance): void {
  lastWebglAddon = instance;
}
let webglConstructError: Error | null = null;

vi.mock('@xterm/addon-webgl', () => ({
  WebglAddon: class {
    #contextLossHandlers: Array<() => void> = [];
    dispose = vi.fn();
    onContextLoss = (handler: () => void) => {
      this.#contextLossHandlers.push(handler);
      return { dispose: vi.fn() };
    };
    fireContextLoss = () => {
      for (const handler of this.#contextLossHandlers) {
        handler();
      }
    };
    constructor() {
      if (webglConstructError) {
        throw webglConstructError;
      }
      setLastWebglAddon(this);
    }
  }
}));

import PtyTerminal from '$lib/components/agent/pty-terminal.svelte';
import { RESIZE_DEBOUNCE_MS } from '$lib/components/agent/pty-output';
import type { PtyOutputMessage } from '$lib/services/tauri-commands';

let resizeCallback: (() => void) | null = null;

async function mountAndGetChannel(
  sessionId: string,
  onClosed?: () => void
): Promise<MockChannel<PtyOutputMessage>> {
  let captured: MockChannel<PtyOutputMessage> | null = null;
  mockPtyStreamOutput.mockImplementation(
    (_sid: string, channel: MockChannel<PtyOutputMessage>) => {
      captured = channel;
      return Promise.resolve(`stream-${sessionId}`);
    }
  );
  render(PtyTerminal, { props: { sessionId, onClosed } });
  await vi.waitFor(() => expect(captured).not.toBeNull());
  return captured!;
}

describe('PtyTerminal', () => {
  beforeEach(() => {
    terminalWrite.mockReset();
    terminalWriteln.mockReset();
    terminalLoadAddon.mockReset();
    registerLinkProvider.mockReset();
    mockEventListen.mockReset();
    mockPtyWriteInput.mockReset().mockResolvedValue(0);
    mockPtyResizeTerminal.mockReset().mockResolvedValue(undefined);
    mockPtyStreamOutput.mockReset();
    mockPtyStopStreamOutput.mockReset().mockResolvedValue(undefined);
    mockFit.mockClear();
    activeTerminal = null;
    nextCols = 80;
    nextRows = 24;
    lastWebglAddon = null;
    webglConstructError = null;
    resizeCallback = null;
    vi.stubGlobal(
      'ResizeObserver',
      class {
        constructor(cb: () => void) {
          resizeCallback = cb;
        }
        observe = vi.fn();
        disconnect = vi.fn();
      }
    );
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('opens nodespace links: a hyperlink handler and a provider for printed URLs', async () => {
    await mountAndGetChannel('links');

    expect(terminalOptions.linkHandler?.allowNonHttpProtocols).toBe(true);
    expect(registerLinkProvider).toHaveBeenCalledTimes(1);
  });

  it('streams raw output bytes over a Tauri Channel and never subscribes to pty-output events', async () => {
    const channel = await mountAndGetChannel('s1');

    expect(mockPtyStreamOutput).toHaveBeenCalledWith('s1', channel);
    expect(mockEventListen).not.toHaveBeenCalled();

    const rawBytes = new Uint8Array([0x1b, 0x5b, 0x33, 0x32, 0x6d, 0x68, 0x69]);
    channel.onmessage(rawBytes.buffer);

    expect(terminalWrite).toHaveBeenCalledTimes(1);
    expect(terminalWrite.mock.calls[0][0]).toEqual(rawBytes);
  });

  it('shows a truncation notice for a dropped-chunks marker on the channel', async () => {
    const channel = await mountAndGetChannel('s2');

    channel.onmessage({ kind: 'dropped', droppedChunks: 42 });

    expect(terminalWrite).toHaveBeenCalledTimes(1);
    const written = terminalWrite.mock.calls[0][0];
    expect(typeof written).toBe('string');
    expect(written).toContain('[output truncated: 42 chunks dropped]');
  });

  it('handles the closed signal on the channel and notifies onClosed', async () => {
    const onClosed = vi.fn();
    const channel = await mountAndGetChannel('s3', onClosed);

    channel.onmessage({ kind: 'closed' });

    expect(terminalWriteln).toHaveBeenCalledTimes(1);
    expect(terminalWriteln.mock.calls[0][0]).toContain('[Session closed]');
    expect(onClosed).toHaveBeenCalledTimes(1);
  });

  it('stops its stream subscription on unmount', async () => {
    await mountAndGetChannel('s-unmount');
    cleanup();
    expect(mockPtyStopStreamOutput).toHaveBeenCalledWith('stream-s-unmount');
  });

  it('coalesces a burst of resizes into one daemon call after the size settles', async () => {
    vi.useFakeTimers();
    await mountAndGetChannel('s-resize');
    mockPtyResizeTerminal.mockClear();

    // Simulate a drag producing rapid resize observations.
    nextCols = 90;
    nextRows = 30;
    resizeCallback?.();
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS / 2);

    nextCols = 110;
    nextRows = 35;
    resizeCallback?.();
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS / 2);

    nextCols = 132;
    nextRows = 42;
    resizeCallback?.();

    // Nothing sent while the drag is still in flight.
    expect(mockPtyResizeTerminal).not.toHaveBeenCalled();

    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);
    expect(mockPtyResizeTerminal).toHaveBeenCalledTimes(1);
    expect(mockPtyResizeTerminal).toHaveBeenCalledWith('s-resize', 132, 42);
  });

  it('skips resize_terminal when columns and rows did not change', async () => {
    vi.useFakeTimers();
    await mountAndGetChannel('s-noop-resize');
    mockPtyResizeTerminal.mockClear();

    // Pixel change that keeps the fitted grid at 80x24.
    nextCols = 80;
    nextRows = 24;
    resizeCallback?.();
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);

    expect(mockPtyResizeTerminal).not.toHaveBeenCalled();
  });

  it('loads WebglAddon and falls back to the DOM renderer on context loss without losing output', async () => {
    const channel = await mountAndGetChannel('s-webgl');

    expect(lastWebglAddon).not.toBeNull();
    expect(terminalLoadAddon).toHaveBeenCalledWith(lastWebglAddon);

    channel.onmessage(new Uint8Array([65]).buffer);
    expect(terminalWrite).toHaveBeenCalledTimes(1);

    lastWebglAddon!.fireContextLoss();
    expect(lastWebglAddon!.dispose).toHaveBeenCalledTimes(1);

    // Output keeps arriving after fallback to the DOM renderer.
    channel.onmessage(new Uint8Array([66]).buffer);
    expect(terminalWrite).toHaveBeenCalledTimes(2);
    expect(terminalWrite.mock.calls[1][0]).toEqual(new Uint8Array([66]));
  });

  it('stays on the DOM renderer when WebGL is unavailable and still receives output', async () => {
    webglConstructError = new Error('WebGL2 not supported');

    const channel = await mountAndGetChannel('s-no-webgl');

    expect(lastWebglAddon).toBeNull();
    channel.onmessage(new Uint8Array([67, 68]).buffer);
    expect(terminalWrite).toHaveBeenCalledTimes(1);
    expect(terminalWrite.mock.calls[0][0]).toEqual(new Uint8Array([67, 68]));
  });

  it('disposes the WebGL addon and stays on the DOM renderer when loadAddon throws', async () => {
    terminalLoadAddon.mockImplementation((addon: unknown) => {
      if (addon === lastWebglAddon) {
        throw new Error('WebGL2 context creation failed');
      }
    });

    const channel = await mountAndGetChannel('s-webgl-activate-fail');

    expect(lastWebglAddon).not.toBeNull();
    expect(lastWebglAddon!.dispose).toHaveBeenCalledTimes(1);

    channel.onmessage(new Uint8Array([69]).buffer);
    expect(terminalWrite).toHaveBeenCalledTimes(1);
    expect(terminalWrite.mock.calls[0][0]).toEqual(new Uint8Array([69]));
  });

  it('subscribes to stream_output before sending the initial resize_terminal', async () => {
    let resolveStream!: (id: string) => void;
    mockPtyStreamOutput.mockImplementation(
      () =>
        new Promise<string>((resolve) => {
          resolveStream = resolve;
        })
    );

    render(PtyTerminal, { props: { sessionId: 's-order' } });

    await vi.waitFor(() => expect(mockPtyStreamOutput).toHaveBeenCalledTimes(1));
    expect(mockPtyResizeTerminal).not.toHaveBeenCalled();

    resolveStream('stream-s-order');
    await vi.waitFor(() => expect(mockPtyResizeTerminal).toHaveBeenCalledTimes(1));
    expect(mockPtyResizeTerminal).toHaveBeenCalledWith('s-order', 80, 24);
  });

  it('skips resize_terminal and invokes onClosed when stream_output rejects with SESSION_NOT_FOUND', async () => {
    const onClosed = vi.fn();
    mockPtyStreamOutput.mockRejectedValue({
      code: 'SESSION_NOT_FOUND',
      message: 'session not found'
    });

    render(PtyTerminal, { props: { sessionId: 's-dead', onClosed } });

    await vi.waitFor(() => expect(onClosed).toHaveBeenCalledTimes(1));
    expect(terminalWriteln).toHaveBeenCalledTimes(1);
    expect(terminalWriteln.mock.calls[0][0]).toContain('[Session closed]');
    expect(mockPtyResizeTerminal).not.toHaveBeenCalled();
  });

  it('clears a pending debounced resize timer on unmount', async () => {
    vi.useFakeTimers();
    await mountAndGetChannel('s-unmount-timer');
    await vi.waitFor(() => expect(mockPtyResizeTerminal).toHaveBeenCalledTimes(1));
    mockPtyResizeTerminal.mockClear();

    nextCols = 140;
    nextRows = 45;
    resizeCallback?.();
    cleanup();

    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS * 2);
    expect(mockPtyResizeTerminal).not.toHaveBeenCalled();
  });

  it('skips stop_stream_output on unmount after the channel already closed', async () => {
    const channel = await mountAndGetChannel('s-closed-unmount');

    channel.onmessage({ kind: 'closed' });
    cleanup();

    expect(mockPtyStopStreamOutput).not.toHaveBeenCalled();
  });
});
