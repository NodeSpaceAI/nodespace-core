// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.

/**
 * Where a link to a comment or a reply leads: the comment it is, or the
 * comment it replies to, and the node that comment is on.
 */
export type CommentTarget = { commentId: string; targetId: string };
