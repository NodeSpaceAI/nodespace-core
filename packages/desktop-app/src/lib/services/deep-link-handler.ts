/**
 * Handles a `nodespace://` link that was opened outside the app.
 *
 * The Rust side (`app-lib/src/deep_link.rs`) validates the URL and sends only a
 * request: a node id, or a note that the link was malformed. This module is the
 * frontend half. It re-checks the id's shape (the payload crosses a process
 * boundary), looks the record up in the open database only, and opens it in a
 * new tab. It never creates, changes or runs anything: the only calls it makes
 * are a read (`lookupNode`) and a tab navigation.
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
export const NOT_READY_MESSAGE = 'Could not open that link: NodeSpace is not ready. Try it again.';

/**
 * How long a link waits for the database. A link that starts the app is pulled
 * as soon as the window can take it, before the daemon has necessarily answered,
 * so a failed lookup is retried on this schedule (about 16 seconds in all)
 * before giving up. Only an answer of "no such record" reports a missing record.
 */
export const RETRY_DELAYS_MS: readonly number[] = [
  250, 500, 1000, 2000, 2000, 2000, 2000, 2000, 2000, 2000
];

/** The answer of a lookup: see `NodeLookup` in navigation-service. */
export type DeepLinkLookup = { status: 'found' } | { status: 'absent' } | { status: 'failed' };

/** The few things the handler needs; injected so it is testable alone. */
export interface DeepLinkDeps {
  lookupNode: (nodeId: string) => Promise<DeepLinkLookup>;
  openInNewTab: (nodeId: string) => void;
  showError: (message: string) => void;
  /** Pause between attempts; defaults to a timer. */
  wait?: (ms: number) => Promise<void>;
}

const defaultWait = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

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
  const wait = deps.wait ?? defaultWait;
  for (let attempt = 0; ; attempt++) {
    let lookup: DeepLinkLookup;
    try {
      lookup = await deps.lookupNode(request.nodeId);
    } catch {
      lookup = { status: 'failed' };
    }
    if (lookup.status === 'found') {
      deps.openInNewTab(request.nodeId);
      return;
    }
    if (lookup.status === 'absent') {
      deps.showError(NOT_IN_DATABASE_MESSAGE);
      return;
    }
    if (attempt >= RETRY_DELAYS_MS.length) {
      deps.showError(NOT_READY_MESSAGE);
      return;
    }
    await wait(RETRY_DELAYS_MS[attempt]);
  }
}
