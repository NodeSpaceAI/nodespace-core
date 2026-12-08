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

import {
  findNodeLinks,
  hyperlinkHandler,
  linksInCells,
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

describe('linksInCells', () => {
  it('maps a link to the columns it occupies, and activating it opens the node', () => {
    const open = vi.fn();
    const [link] = linksInCells(cells(`ab nodespace://${ID}`), 4, open);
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
    const [link] = linksInCells(line, 1, vi.fn());
    expect(link.range.start.x).toBe(4);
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

    handler.activate(new MouseEvent('click'), 'https://example.com', range);
    expect(openUrl).toHaveBeenCalledWith('https://example.com');
  });

  it('opens nothing for any other scheme or a malformed node link', () => {
    const open = vi.fn();
    const handler = hyperlinkHandler(open, vi.fn());
    const range = { start: { x: 1, y: 1 }, end: { x: 1, y: 1 } };
    for (const uri of ['file:///etc/passwd', 'javascript:alert(1)', 'nodespace://abc-123']) {
      handler.activate(new MouseEvent('click'), uri, range);
    }
    expect(open).not.toHaveBeenCalled();
    expect(openUrl).not.toHaveBeenCalled();
  });
});
