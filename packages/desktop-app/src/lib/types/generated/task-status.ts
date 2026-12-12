// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.

/**
 * Where a task stands.
 *
 * The six core statuses are named, in workflow order; any other string is a
 * status a user added to the task schema. `needs_input` means the task cannot
 * go on without an answer from the person named in `waiting_on`, and is not
 * starting the work. `in_review` is work that is finished and waiting on
 * review, so a task in review has been started.
 */
export type TaskStatus =
  'open' | 'in_progress' | 'needs_input' | 'in_review' | 'done' | 'cancelled' | string;
