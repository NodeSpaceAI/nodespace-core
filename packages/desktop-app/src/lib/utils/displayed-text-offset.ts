/**
 * A selection in a node's rendered view, as a range of the node's displayed text.
 *
 * The displayed text is what the daemon anchors range comments to (GetHighlights): the
 * text a reader sees, one line break per `<br>`, and a mention as one U+FFFC character
 * whatever title it shows. These helpers count a view element's DOM the same way, so a
 * DOM selection maps to the start, end and quote the daemon stores. A selection that
 * starts or ends inside a mention takes the whole mention.
 *
 * Unlike rendered-text-offset (which counts a mention's title character by character,
 * to map a click to the markdown source), these count a mention as one character.
 */

import type { CommentRange } from '$lib/types';
import { MENTION_PLACEHOLDER } from '$lib/design/components/view-mode-parser';

/** A mention in a view: a `nodespace://` link, or a reference to a node that is gone. */
function isMention(node: Node): boolean {
  return (
    node instanceof Element &&
    (node.matches('a[href^="nodespace://"]') || node.classList.contains('ns-noderef-missing'))
  );
}

/** The displayed text of a node's view element. */
export function viewElementDisplayedText(element: HTMLElement): string {
  let text = '';
  const walk = (node: Node): void => {
    if (node.nodeType === Node.TEXT_NODE) text += node.textContent ?? '';
    else if (node.nodeName === 'BR') text += '\n';
    else if (isMention(node)) text += MENTION_PLACEHOLDER;
    else node.childNodes.forEach(walk);
  };
  element.childNodes.forEach(walk);
  return text;
}

/** How many displayed-text units a DOM subtree takes. */
function displayedLength(node: Node): number {
  if (node.nodeType === Node.TEXT_NODE) return (node.textContent ?? '').length;
  if (node.nodeName === 'BR' || isMention(node)) return 1;
  let total = 0;
  node.childNodes.forEach((child) => (total += displayedLength(child)));
  return total;
}

/**
 * The displayed-text offset of the DOM position `(container, offset)` in `viewElement`,
 * or null when it is outside it. A position inside a mention moves to the mention's
 * start for the start of a selection and to its end for the end of one.
 */
export function displayedOffsetTo(
  viewElement: HTMLElement,
  container: Node,
  offset: number,
  side: 'start' | 'end'
): number | null {
  if (container !== viewElement && !viewElement.contains(container)) return null;
  let count = 0;
  let found: number | null = null;

  const walk = (node: Node): void => {
    if (found !== null) return;
    if (isMention(node)) {
      if (node === container || node.contains(container)) {
        found = side === 'start' ? count : count + 1;
        return;
      }
      count += 1;
      return;
    }
    if (node === container) {
      if (node.nodeType === Node.TEXT_NODE) {
        found = count + Math.min(offset, (node.textContent ?? '').length);
      } else {
        const children = Array.from(node.childNodes).slice(0, offset);
        found = count + children.reduce((sum, child) => sum + displayedLength(child), 0);
      }
      return;
    }
    if (node.nodeType === Node.TEXT_NODE) count += (node.textContent ?? '').length;
    else if (node.nodeName === 'BR') count += 1;
    else node.childNodes.forEach(walk);
  };

  walk(viewElement);
  return found;
}

/**
 * The part of the node's displayed text a DOM range selects: its start, end and quote.
 * Null when the range is empty, is not wholly inside `viewElement`, or the view does not
 * render `displayedText` (the daemon's displayed text of the node), since its positions
 * would then name other text.
 */
export function selectedDisplayedRange(
  viewElement: HTMLElement,
  range: Range,
  displayedText: string
): CommentRange | null {
  if (viewElementDisplayedText(viewElement) !== displayedText) return null;
  const start = displayedOffsetTo(viewElement, range.startContainer, range.startOffset, 'start');
  const end = displayedOffsetTo(viewElement, range.endContainer, range.endOffset, 'end');
  if (start === null || end === null || start >= end) return null;
  const quote = displayedText.slice(start, end);
  if (!quote.trim()) return null;
  return { start, end, quote };
}
