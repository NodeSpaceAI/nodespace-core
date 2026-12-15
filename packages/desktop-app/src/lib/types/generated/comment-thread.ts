// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.
import type { CommentRange } from './comment-range';
import type { NodeEnvelope } from './node-envelope';
import type { NodeReference } from './node-reference';

/**
 * A comment with its replies, as the app reads a page's comments: the
 * comment, the node it is on, its range and where that is drawn now, who
 * wrote the comment and each reply, and which of them the reader may not
 * change.
 */
export type CommentThread = {
  comment: NodeEnvelope;
  /**
   * The node the comment is on.
   */
  targetId: string;
  /**
   * The part of the node's text the comment covers; empty for a comment
   * on the whole node.
   */
  range: CommentRange | null;
  /**
   * Where the range is drawn in the node's displayed text as it is now;
   * empty for a comment on the whole node and for a range comment whose
   * highlight is lost.
   */
  highlight: CommentRange | null;
  /**
   * A range comment whose quote can no longer be found in the node: shown
   * among the whole-node comments with its quote.
   */
  highlightLost: boolean;
  /**
   * Its replies, the comments that reply to it, oldest first and then
   * by id.
   */
  replies: Array<NodeEnvelope>;
  /**
   * Who wrote the comment and each reply, keyed by the comment's or the
   * reply's id. One with no recorded author is absent.
   */
  authors: { [key in string]: NodeReference };
  /**
   * The ids, of the comment and its replies, that the person reading may
   * not edit or delete, so the app offers neither on them. Empty when the
   * build reading the database restricts nobody, as core on its own does.
   */
  locked: Array<string>;
};
