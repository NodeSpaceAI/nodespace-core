/**
 * The listeners of nodes the daemon sent that the node store took into confirmed state.
 *
 * The store reports each such node here and does not know who listens: the edit session
 * is one ([The node store keeps confirmed and pending state apart](nodespace://fe3566ae-281c-494c-b5bd-ae77dc03c6e1)).
 * The registry is a module of its own so a listener can be registered without importing
 * the store, and survives `SharedNodeStore.resetInstance()`.
 */

import type { Node } from '$lib/types';

const listeners = new Set<(node: Node) => void>();

/** Listen for each daemon node the store takes into confirmed state. Returns the unsubscribe function. */
export function onRemoteNodeApplied(listener: (node: Node) => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Report a daemon node the store took into confirmed state to every listener. */
export function reportRemoteNodeApplied(node: Node, onListenerError: (error: unknown) => void): void {
  for (const listener of listeners) {
    try {
      listener(node);
    } catch (error) {
      onListenerError(error);
    }
  }
}
