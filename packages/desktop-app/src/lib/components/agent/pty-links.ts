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
import type {
  IBufferCell,
  IBufferLine,
  ILink,
  ILinkHandler,
  ILinkProvider,
  Terminal
} from '@xterm/xterm';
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
 * The links in a run of terminal rows that make one logical line (a line the
 * terminal soft-wrapped spans several rows), as xterm links that call `open`
 * with the node id. `rows[0]` is buffer row `firstY` (1-based), and a link may
 * start on one row and end on the next. Positions come from the cells, not the
 * text, so a wide character before a link does not shift its range.
 */
export function linksInRows(
  rows: readonly (readonly LineCell[])[],
  firstY: number,
  open: (nodeId: string) => void
): ILink[] {
  let text = '';
  const positionOf: { x: number; y: number }[] = [];
  rows.forEach((cells, row) => {
    cells.forEach((cell, column) => {
      // The second half of a wide character has width 0 and no text of its own.
      if (cell.width === 0) return;
      const chars = cell.chars || ' ';
      for (let i = 0; i < chars.length; i++) positionOf.push({ x: column + 1, y: firstY + row });
      text += chars;
    });
  });
  return findNodeLinks(text).map((link) => ({
    range: { start: positionOf[link.start], end: positionOf[link.end - 1] },
    text: link.url,
    activate: () => open(link.nodeId)
  }));
}

/** The cells of `line` up to the terminal's width, read through one reused cell. */
function cellsOf(line: IBufferLine, cols: number, cell: IBufferCell): LineCell[] {
  const cells: LineCell[] = [];
  // A line can be longer than the terminal is wide (a narrowed screen that
  // was not reflowed); what lies past the edge is not on screen.
  for (let x = 0; x < Math.min(line.length, cols); x++) {
    const read = line.getCell(x, cell);
    cells.push({ chars: read?.getChars() ?? '', width: read?.getWidth() ?? 1 });
  }
  return cells;
}

/**
 * How many soft-wrapped rows either side of the hovered one are read. A node
 * link is under 60 characters, so at 30 columns or more two rows reach one
 * that starts or ends on a neighbour; narrower, a link that spans more rows is
 * not found from its middle ones. A long wrapped line (minified JSON, a base64
 * blob) costs a few rows on hover, not all of them.
 */
const ROWS_AROUND = 2;

/**
 * Finds the `nodespace://` URLs printed as text in the terminal. A row the
 * terminal soft-wrapped is read with up to {@link ROWS_AROUND} rows it
 * continues and that continue it, so a URL broken across them is still found.
 * A line the program broke itself, with a newline (as a harness that wraps its
 * own output does), is two lines, and a URL split that way is not a link.
 */
export function nodeLinkProvider(
  terminal: Pick<Terminal, 'cols' | 'buffer'>,
  open: (nodeId: string) => void
): ILinkProvider {
  return {
    provideLinks(y, callback) {
      const buffer = terminal.buffer.active;
      const cell = buffer.getNullCell();
      // `y` is 1-based; the buffer is indexed from 0.
      const row = y - 1;
      let first = row;
      while (first > row - ROWS_AROUND && first > 0 && buffer.getLine(first)?.isWrapped) first--;
      const rows: LineCell[][] = [];
      for (let index = first; index <= row + ROWS_AROUND; index++) {
        const line = buffer.getLine(index);
        if (!line || (index > first && !line.isWrapped)) break;
        rows.push(cellsOf(line, terminal.cols, cell));
      }
      const links = linksInRows(rows, first + 1, open).filter(
        (link) => link.range.start.y <= y && link.range.end.y >= y
      );
      callback(links.length > 0 ? links : undefined);
    }
  };
}

/**
 * Opens an OSC 8 hyperlink: a `nodespace://` link in the app on a click, a web
 * link in the browser only on Cmd- or Ctrl-click, since its visible text, which
 * an agent wrote, can hide where it goes, and nothing else.
 */
export function hyperlinkHandler(
  open: (nodeId: string) => void,
  onError: (error: unknown) => void
): ILinkHandler {
  return {
    allowNonHttpProtocols: true,
    activate(event, uri) {
      const nodeId = parseExternalNodespaceUrl(uri);
      if (nodeId) {
        open(nodeId);
      } else if (isExternalUrl(uri) && (event.metaKey || event.ctrlKey)) {
        openUrl(uri).catch(onError);
      }
    }
  };
}
