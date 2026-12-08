/**
 * pty-links — `nodespace://` links in an agent's terminal open the node.
 *
 * A harness draws a titled link either as an OSC 8 hyperlink (the terminal's
 * link handler) or as the title with its URL beside it (the link provider), so
 * both must reach the node, and nothing but a valid node link may.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';

const openUrl = vi.fn().mockResolvedValue(undefined);
vi.mock('$lib/utils/external-links', async (importOriginal) => ({
  ...(await importOriginal<typeof import('$lib/utils/external-links')>()),
  openUrl: (url: string) => openUrl(url)
}));

import type { IBufferLine, ILink } from '@xterm/xterm';
import {
  findNodeLinks,
  hyperlinkHandler,
  linksInRows,
  nodeLinkProvider,
  type LineCell
} from '$lib/components/agent/pty-links';

const ID = '1f9de3da-ae90-457b-aacf-819d58301f8c';

const cells = (text: string): LineCell[] => [...text].map((chars) => ({ chars, width: 1 }));

describe('findNodeLinks', () => {
  it('finds the URL Claude Code prints beside a title, without the closing parenthesis', () => {
    const text = `Open Login times out (nodespace://${ID}) now.`;
    const [link] = findNodeLinks(text);
    expect(link.nodeId).toBe(ID);
    expect(text.slice(link.start, link.end)).toBe(`nodespace://${ID}`);
  });

  it('leaves sentence punctuation after a bare link out of it', () => {
    const [link] = findNodeLinks(`See nodespace://${ID}.`);
    expect(link.url).toBe(`nodespace://${ID}`);
  });

  it('finds a date id and several links on one line', () => {
    const links = findNodeLinks(`nodespace://2026-12-08 and nodespace://node/${ID}`);
    expect(links.map((l) => l.nodeId)).toEqual(['2026-12-08', ID]);
  });

  it('ignores what is not a node link', () => {
    expect(findNodeLinks('nodespace://abc-123 nodespace:// https://example.com')).toEqual([]);
    expect(findNodeLinks(`nodespace://${ID}#frag`)).toEqual([]);
  });
});

describe('linksInRows', () => {
  it('maps a link to the columns it occupies, and activating it opens the node', () => {
    const open = vi.fn();
    const [link] = linksInRows([cells(`ab nodespace://${ID}`)], 4, open);
    expect(link.range).toEqual({ start: { x: 4, y: 4 }, end: { x: 3 + 12 + ID.length, y: 4 } });
    link.activate(new MouseEvent('click'), link.text);
    expect(open).toHaveBeenCalledWith(ID);
  });

  it('counts a wide character before a link as two columns', () => {
    const line: LineCell[] = [
      { chars: '世', width: 2 },
      { chars: '', width: 0 },
      ...cells(` nodespace://${ID}`)
    ];
    const [link] = linksInRows([line], 1, vi.fn());
    expect(link.range.start.x).toBe(4);
  });
});

/** A buffer line for `text`, one cell per character. */
function bufferLine(text: string, isWrapped: boolean): IBufferLine {
  return {
    isWrapped,
    length: text.length,
    getCell: (x: number) => ({ getChars: () => text[x] ?? '', getWidth: () => 1 })
  } as unknown as IBufferLine;
}

function provide(lines: IBufferLine[], y: number): ILink[] {
  let found: ILink[] = [];
  nodeLinkProvider((index) => lines[index], vi.fn()).provideLinks(y, (links) => {
    found = links ?? [];
  });
  return found;
}

describe('nodeLinkProvider', () => {
  it('reads row y (1-based) from buffer index y - 1', () => {
    const lines = [bufferLine('nothing here', false), bufferLine(`nodespace://${ID}`, false)];
    expect(provide(lines, 1)).toEqual([]);
    expect(provide(lines, 2).map((l) => l.range.start)).toEqual([{ x: 1, y: 2 }]);
  });

  it('finds a URL the terminal wrapped across two rows, from either row', () => {
    const url = `nodespace://${ID}`;
    const lines = [bufferLine(`Open Login (${url.slice(0, 20)}`, false), bufferLine(`${url.slice(20)}) now`, true)];
    for (const y of [1, 2]) {
      const [link] = provide(lines, y);
      expect(link.text).toBe(url);
      expect(link.range).toEqual({ start: { x: 13, y: 1 }, end: { x: url.length - 20, y: 2 } });
    }
  });

  it('does not join a line the program broke itself', () => {
    const url = `nodespace://${ID}`;
    const lines = [bufferLine(url.slice(0, 20), false), bufferLine(url.slice(20), false)];
    expect(provide(lines, 1)).toEqual([]);
    expect(provide(lines, 2)).toEqual([]);
  });
});

describe('hyperlinkHandler', () => {
  beforeEach(() => openUrl.mockClear());

  it('opens a nodespace hyperlink in the app and a web link in the browser', () => {
    const open = vi.fn();
    const handler = hyperlinkHandler(open, vi.fn());
    expect(handler.allowNonHttpProtocols).toBe(true);
    const range = { start: { x: 1, y: 1 }, end: { x: 1, y: 1 } };

    handler.activate(new MouseEvent('click'), `nodespace://${ID}`, range);
    expect(open).toHaveBeenCalledWith(ID);

    handler.activate(new MouseEvent('click', { metaKey: true }), 'https://example.com', range);
    expect(openUrl).toHaveBeenCalledWith('https://example.com');
  });

  it('opens a web hyperlink only on Cmd- or Ctrl-click', () => {
    const handler = hyperlinkHandler(vi.fn(), vi.fn());
    const range = { start: { x: 1, y: 1 }, end: { x: 1, y: 1 } };
    handler.activate(new MouseEvent('click'), 'https://example.com', range);
    expect(openUrl).not.toHaveBeenCalled();
    handler.activate(new MouseEvent('click', { ctrlKey: true }), 'https://example.com', range);
    expect(openUrl).toHaveBeenCalledTimes(1);
  });

  it('opens nothing for any other scheme or a malformed node link', () => {
    const open = vi.fn();
    const handler = hyperlinkHandler(open, vi.fn());
    const range = { start: { x: 1, y: 1 }, end: { x: 1, y: 1 } };
    for (const uri of ['file:///etc/passwd', 'javascript:alert(1)', 'nodespace://abc-123']) {
      handler.activate(new MouseEvent('click', { metaKey: true }), uri, range);
    }
    expect(open).not.toHaveBeenCalled();
    expect(openUrl).not.toHaveBeenCalled();
  });
});
