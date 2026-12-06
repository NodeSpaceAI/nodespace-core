// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.

/**
 * The part of a node's text a range comment covers, as its `comment_on`
 * edge stores it. A comment without one is on the whole node.
 *
 * `start` and `end` count the node's displayed text in UTF-16 code units,
 * and `quote` is the displayed text they covered when the comment was
 * made, kept so the range can be found again after the text changes.
 */
export type CommentRange = { start: number; end: number; quote: string };
