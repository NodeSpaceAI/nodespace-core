// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.
import type { CommentRange } from './comment-range';

/**
 * One range comment's stored range and where it is drawn now.
 */
export type RangeHighlight = {
  commentId: string;
  range: CommentRange;
  /**
   * Where it is drawn in the displayed text; empty when it is lost.
   */
  highlight: CommentRange | null;
};
