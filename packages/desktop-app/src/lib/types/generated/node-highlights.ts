// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.
import type { RangeHighlight } from './range-highlight';

/**
 * A node's displayed text and where each of its range comments is drawn
 * in it now, as the app reads them to draw highlights on the node and to
 * map a selection to a range.
 */
export type NodeHighlights = {
  /**
   * What a reader sees of the node's content: markdown syntax removed and
   * a mention as one U+FFFC character. Empty when the node's type is not
   * shown as inline markdown, which takes whole-node comments only.
   */
  displayedText: string | null;
  /**
   * Each range comment on the node, oldest first and then by id.
   */
  highlights: Array<RangeHighlight>;
};
