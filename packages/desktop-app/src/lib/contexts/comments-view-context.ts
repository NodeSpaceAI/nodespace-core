/**
 * The comments context a node viewer gives the rows it renders: the root node whose
 * comments the viewer shows and the pane it is in, so a row can show its own count and
 * open the viewer's Comments panel on itself. A row rendered outside a viewer has none
 * and shows no count.
 */

import { getContext, setContext } from 'svelte';

const KEY = Symbol('comments-view');

export interface CommentsView {
  /** The root node the viewer is open on. */
  readonly rootId: string;
  readonly paneId: string;
}

/** Called by a viewer during its initialisation. */
export function setCommentsView(view: CommentsView): void {
  setContext(KEY, view);
}

/** Called by a row during its initialisation; undefined outside a viewer. */
export function getCommentsView(): CommentsView | undefined {
  return getContext<CommentsView | undefined>(KEY);
}
