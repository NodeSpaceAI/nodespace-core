/**
 * Handles a `nodespace://` link that was opened outside the app.
 *
 * The Rust side (`app-lib/src/deep_link.rs`) validates the URL and sends only a
 * request: a node id, or a note that the link was malformed. This module is the
 * frontend half. It re-checks the id's shape (the payload crosses a process
 * boundary), looks the record up in the open database only, and opens it in a
 * new tab. It never creates, changes or runs anything: the only calls it makes
 * are a read (`resolveNodeTarget`) and a tab navigation.
 */

import { isValidNodeIdShape } from '$lib/utils/external-links';

/** What `take_pending_deep_link` returns. */
export type DeepLinkRequest = { kind: 'node'; nodeId: string } | { kind: 'invalid' };

/**
 * Sent with no payload when a request is waiting. The frontend pulls the request
 * with `take_pending_deep_link`, which consumes it, so a request is acted on
 * once however the event and the first pull race.
 */
export const DEEP_LINK_EVENT = 'deep-link:pending';

export const INVALID_LINK_MESSAGE = 'Not a valid NodeSpace link';
export const NOT_IN_DATABASE_MESSAGE = 'That record is not in the open database';

/** The few things the handler needs; injected so it is testable alone. */
export interface DeepLinkDeps {
  resolveNodeTarget: (nodeId: string) => Promise<unknown | null>;
  openInNewTab: (nodeId: string) => void;
  showError: (message: string) => void;
}

/**
 * Act on one request. Never throws: any failure becomes a status message.
 */
export async function handleDeepLinkRequest(
  request: DeepLinkRequest | null | undefined,
  deps: DeepLinkDeps
): Promise<void> {
  if (!request) return;
  if (request.kind !== 'node' || !isValidNodeIdShape(request.nodeId)) {
    deps.showError(INVALID_LINK_MESSAGE);
    return;
  }
  try {
    const target = await deps.resolveNodeTarget(request.nodeId);
    if (!target) {
      deps.showError(NOT_IN_DATABASE_MESSAGE);
      return;
    }
    deps.openInNewTab(request.nodeId);
  } catch {
    deps.showError(NOT_IN_DATABASE_MESSAGE);
  }
}
