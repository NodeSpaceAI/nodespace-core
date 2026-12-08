/**
 * `nodespace://` links in an agent's terminal.
 *
 * An agent names a record as a `[Title](nodespace://<id>)` link. A harness
 * draws it either as an OSC 8 hyperlink on the title, which xterm hands to the
 * terminal's `linkHandler`, or as the title with the URL printed beside it,
 * which only a link provider finds. This module serves both, and a click opens
 * the node inside the app. Only the forms {@link parseExternalNodespaceUrl}
 * accepts become links: terminal output is text a program wrote, as untrusted
 * as a link from outside the app.
 */
import type { IBufferLine, ILink, ILinkHandler, ILinkProvider } from '@xterm/xterm';
import { isExternalUrl, openUrl, parseExternalNodespaceUrl } from '$lib/utils/external-links';

/** A `nodespace://` link found in a line of text. */
export interface TextNodeLink {
  /** Index of the link's first character. */
  start: number;
  /** Index just past the link's last character. */
  end: number;
  url: string;
  nodeId: string;
}

// A run that may be a link: the scheme and everything up to a character that
// cannot be part of one, or that ends one in prose or markdown.
const CANDIDATE = /nodespace:\/\/[^\s()[\]<>"'`]+/gi;
// Sentence punctuation right after a link is not part of it.
const TRAILING_PUNCTUATION = /[.,;:!?]+$/;

/** Every `nodespace://` link in `text` that names a node, in order. */
export function findNodeLinks(text: string): TextNodeLink[] {
  const links: TextNodeLink[] = [];
  for (const match of text.matchAll(CANDIDATE)) {
    const url = match[0].replace(TRAILING_PUNCTUATION, '');
    const nodeId = parseExternalNodespaceUrl(url);
    if (nodeId) links.push({ start: match.index, end: match.index + url.length, url, nodeId });
  }
  return links;
}

/** One cell of a terminal line: its characters and how many columns it takes. */
export interface LineCell {
  chars: string;
  width: number;
}

/**
 * The links in a terminal line, as xterm links on row `y` (1-based) that call
 * `open` with the node id. Columns come from the cells, not the text, so a wide
 * character before a link does not shift its range.
 */
export function linksInCells(
  cells: readonly LineCell[],
  y: number,
  open: (nodeId: string) => void
): ILink[] {
  let text = '';
  const columnOf: number[] = [];
  cells.forEach((cell, column) => {
    // The second half of a wide character has width 0 and no text of its own.
    if (cell.width === 0) return;
    const chars = cell.chars || ' ';
    for (let i = 0; i < chars.length; i++) columnOf.push(column);
    text += chars;
  });
  return findNodeLinks(text).map((link) => ({
    range: {
      start: { x: columnOf[link.start] + 1, y },
      end: { x: columnOf[link.end - 1] + 1, y }
    },
    text: link.url,
    activate: () => open(link.nodeId)
  }));
}

function cellsOf(line: IBufferLine): LineCell[] {
  const cells: LineCell[] = [];
  for (let x = 0; x < line.length; x++) {
    const cell = line.getCell(x);
    cells.push({ chars: cell?.getChars() ?? '', width: cell?.getWidth() ?? 1 });
  }
  return cells;
}

/** Finds the `nodespace://` URLs printed as text in the terminal's lines. */
export function nodeLinkProvider(
  getLine: (index: number) => IBufferLine | undefined,
  open: (nodeId: string) => void
): ILinkProvider {
  return {
    provideLinks(y, callback) {
      const line = getLine(y - 1);
      const links = line ? linksInCells(cellsOf(line), y, open) : [];
      callback(links.length > 0 ? links : undefined);
    }
  };
}

/**
 * Opens an OSC 8 hyperlink: a `nodespace://` link in the app, a web link in
 * the browser, and nothing else.
 */
export function hyperlinkHandler(
  open: (nodeId: string) => void,
  onError: (error: unknown) => void
): ILinkHandler {
  return {
    allowNonHttpProtocols: true,
    activate(_event, uri) {
      const nodeId = parseExternalNodespaceUrl(uri);
      if (nodeId) {
        open(nodeId);
      } else if (isExternalUrl(uri)) {
        openUrl(uri).catch(onError);
      }
    }
  };
}
