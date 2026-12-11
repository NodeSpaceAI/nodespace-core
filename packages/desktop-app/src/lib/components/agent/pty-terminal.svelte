<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { Terminal } from '@xterm/xterm';
  import { FitAddon } from '@xterm/addon-fit';
  import { WebglAddon } from '@xterm/addon-webgl';
  import { Channel } from '@tauri-apps/api/core';
  import {
    ptyWriteInput,
    ptyResizeTerminal,
    ptyStreamOutput,
    ptyStopStreamOutput,
    type PtyOutputMessage,
  } from '$lib/services/tauri-commands';
  import { isCommandError } from '$lib/types/errors';
  import { createLogger } from '$lib/utils/logger';
  import { formatDroppedNotice, RESIZE_DEBOUNCE_MS } from './pty-output';
  import { hyperlinkHandler, nodeLinkProvider } from './pty-links';
  import { openNodeLink } from '$lib/services/open-node-link';

  const log = createLogger('PtyTerminal');

  let { sessionId, onClosed }: { sessionId: string; onClosed?: () => void } = $props();

  let terminalEl: HTMLDivElement;
  let terminal: Terminal;
  let fitAddon: FitAddon;
  let resizeObserver: ResizeObserver | null = null;
  let resizeTimer: ReturnType<typeof setTimeout> | null = null;
  let streamId: string | null = null;
  let destroyed = false;

  onMount(async () => {
    terminal = new Terminal({
      cursorBlink: true,
      fontFamily: 'JetBrains Mono, Menlo, Monaco, Consolas, monospace',
      fontSize: 13,
      theme: {
        background: 'hsl(222 47% 8%)',
        foreground: 'hsl(0 0% 90%)',
        cursor: 'hsl(210 100% 70%)',
        selectionBackground: 'hsl(210 100% 50% / 0.3)',
      },
      // A record an agent names opens in the app: drawn as a hyperlink here,
      // or printed as its URL and found by the link provider below.
      linkHandler: hyperlinkHandler(openNodeLink, (e) => log.warn('opening a link failed', e)),
    });
    terminal.registerLinkProvider(nodeLinkProvider(terminal, openNodeLink));

    fitAddon = new FitAddon();
    terminal.loadAddon(fitAddon);
    terminal.open(terminalEl);

    // Load WebGL after open() so xterm.js has a container for its canvas. When
    // WebGL is unavailable or its context is lost, dispose the addon so
    // xterm.js stays on its DOM renderer without interrupting the output stream.
    let webglAddon: WebglAddon | null = null;
    try {
      webglAddon = new WebglAddon();
      webglAddon.onContextLoss(() => {
        log.warn('WebGL context lost; falling back to DOM renderer', { sessionId });
        webglAddon?.dispose();
        webglAddon = null;
      });
      terminal.loadAddon(webglAddon);
    } catch (e) {
      log.warn('WebGL renderer unavailable; staying on DOM renderer', e);
      webglAddon?.dispose();
      webglAddon = null;
    }

    fitAddon.fit();

    let lastCols: number | null = null;
    let lastRows: number | null = null;

    function syncSize(): void {
      fitAddon.fit();
      const { cols, rows } = terminal;
      if (cols <= 0 || rows <= 0) return;
      if (cols === lastCols && rows === lastRows) return;
      lastCols = cols;
      lastRows = rows;
      ptyResizeTerminal(sessionId, cols, rows).catch((e) =>
        log.warn('resize_terminal failed', e)
      );
    }

    // Forward keystrokes to the PTY
    terminal.onData(async (data) => {
      try {
        await ptyWriteInput(sessionId, Array.from(new TextEncoder().encode(data)));
      } catch (e) {
        log.warn('write_input failed', e);
      }
    });

    // Stream raw PTY bytes, dropped-chunk markers, and the closed sentinel
    // over a single ordered Tauri IPC channel. Subscribe before triggering the
    // initial resize so any SIGWINCH redraw is captured and a dead session
    // never receives a spurious resize_terminal call.
    let streamClosed = false;
    const channel = new Channel<PtyOutputMessage>((message) => {
      if (destroyed) return;
      if (message instanceof ArrayBuffer) {
        terminal.write(new Uint8Array(message));
      } else if (message.kind === 'dropped') {
        // The daemon discarded output because this stream fell behind a
        // burst; mark the gap so the user knows the rendering is incomplete.
        log.warn('PTY output dropped', { sessionId, droppedChunks: message.droppedChunks });
        terminal.write(formatDroppedNotice(message.droppedChunks));
      } else if (message.kind === 'closed') {
        streamClosed = true;
        streamId = null;
        terminal.writeln('\r\n\x1b[33m[Session closed]\x1b[0m');
        onClosed?.();
      }
    });

    try {
      const id = await ptyStreamOutput(sessionId, channel);
      if (destroyed) {
        ptyStopStreamOutput(id).catch((e) => log.warn('stop_stream_output failed', e));
        return;
      }
      if (streamClosed) {
        return;
      }
      streamId = id;
    } catch (e) {
      if (!destroyed) {
        log.warn('stream_output failed', e);
        if (isCommandError(e) && e.code === 'SESSION_NOT_FOUND') {
          terminal.writeln('\r\n\x1b[33m[Session closed]\x1b[0m');
          onClosed?.();
        }
      }
      return;
    }

    syncSize();

    // Coalesce resize bursts so dragging a pane or window sends one resize
    // after the size settles, and skip calls when cols and rows did not change.
    resizeObserver = new ResizeObserver(() => {
      if (resizeTimer !== null) {
        clearTimeout(resizeTimer);
      }
      resizeTimer = setTimeout(() => {
        resizeTimer = null;
        if (!destroyed) {
          syncSize();
        }
      }, RESIZE_DEBOUNCE_MS);
    });
    resizeObserver.observe(terminalEl);
  });

  onDestroy(() => {
    destroyed = true;
    if (resizeTimer !== null) {
      clearTimeout(resizeTimer);
      resizeTimer = null;
    }
    resizeObserver?.disconnect();
    if (streamId !== null) {
      const id = streamId;
      streamId = null;
      ptyStopStreamOutput(id).catch((e) => log.warn('stop_stream_output failed', e));
    }
    terminal?.dispose();
  });
</script>

<div bind:this={terminalEl} class="pty-terminal"></div>

<style>
  .pty-terminal {
    width: 100%;
    height: 100%;
    overflow: hidden;
    background: hsl(222 47% 8%);
  }

  /* xterm.js injects its own styles; ensure its canvas fills the container */
  :global(.pty-terminal .xterm) {
    height: 100%;
  }

  :global(.pty-terminal .xterm-viewport) {
    overflow-y: auto;
  }
</style>
