/**
 * Remote-update policy for SharedNodeStore.
 *
 * Extracted from the skip-while-editing guard inline in `setNode` /
 * `batchSetNodes`. A daemon-broadcast event (`source.type === 'database'`)
 * arriving for a node whose edit session holds an unsaved draft — or that has
 * a local write pending — would otherwise overwrite the optimistic store with
 * the *older* server-confirmed state. The optimistic state is authoritative
 * until persistence settles. A node in session whose draft still equals its
 * base takes the update ([An explicit edit session owns a focused node's draft
 * and caret](nodespace://502f49b8-b2ec-43a5-b939-86051b5ba5bc)).
 *
 * `decideRemoteUpdate` is a pure function: it takes the incoming node, the
 * existing local node (if any), the update source, and the caller's
 * pre-computed editing state, and returns a decision the caller applies.
 * It does not read `focusManager` or `PersistenceCoordinator` itself — the
 * caller computes `hasUnsavedDraft`/`hasPending` once (each is a live read that
 * can disagree between two reads within the same guard) and passes them in,
 * so this module stays reactivity-free and independently testable.
 *
 * Own-write echo classification (ADR-026 C5 extension): earlier versions of
 * this module guessed whether an incoming broadcast was this client's own
 * write looping back, by comparing its content against the last content this
 * client sent (`isPlausibleOwnEcho`). That guess was inherently racy across an
 * async network round-trip and repeatedly produced false-positive/false-
 * negative conflict toasts — the exact failure mode ADR-026's C5 amendment
 * already rejected for a prior client-side heuristic. The daemon now
 * suppresses a connection's own write echoes before they ever reach
 * `WatchNodes` (`packages/daemon/src/services/node_service.rs`,
 * `x-ns-client-id`-scoped `NodeService::with_client()`), so a `database`-
 * sourced event reaching this module can no longer be this client's own
 * echo of a write made through the SAME gRPC connection. No content
 * comparison is needed or performed here anymore.
 *
 * In-process writers are a separate case the daemon-side fix above does not
 * cover: a writer running inside the daemon writes to the local DB through
 * its own `NodeService::with_client(...)` (ADR-027), not over the gRPC
 * connection the desktop app's `x-ns-client-id` header scopes — so a stale
 * replay from such a writer can still reach this module as a
 * `database`-sourced event whose version is not ahead of the local
 * optimistic version. The `incomingIsNewer` check below guards
 * against exactly that: only a version genuinely ahead of local is treated
 * as a real conflict.
 */

import { isA } from '$lib/types/core-node-types';
import type { Node } from '$lib/types';
import type { UpdateSource } from '$lib/types/update-protocol';

export interface EditingState {
  /** The node is in an edit session whose draft differs from the base it opened with. */
  hasUnsavedDraft: boolean;
  hasPending: boolean;
}

export type RemoteUpdateDecision =
  | { apply: true }
  | {
      apply: false;
      /** Raise a version-mismatch conflict notification (foreign write to an actively-edited node). */
      notifyConflict: boolean;
    };

/**
 * Core remote-update policy. Given the incoming node, the existing local
 * node (undefined if this id has never been seen locally), the update
 * source, and the caller's editing state, decide whether the caller should
 * apply the incoming node to the store.
 *
 * A `database`-sourced update to a node with an unsaved draft or a pending
 * write is never applied — the optimistic local content is protected. A
 * conflict notification is raised only when the incoming version is
 * strictly newer than the local version (a genuine foreign write); a
 * same-or-older version is a stale broadcast (most commonly a replayed
 * write — same-connection echoes are now suppressed daemon-side, see this
 * module's doc comment) and must not raise a phantom notification.
 *
 * ai-chat nodes are exempt from the focus/content-editing skip — see
 * `shouldSkipStaleAiChatUpdate` for that separate guard (version, plus a
 * same-version-with-a-pending-write check — not focus).
 */
export function decideRemoteUpdate(
  incoming: Node,
  existingNode: Node | undefined,
  source: UpdateSource,
  editingState: EditingState
): RemoteUpdateDecision {
  const isDatabaseSource = source.type === 'database';
  const isActivelyEdited = editingState.hasUnsavedDraft || editingState.hasPending;

  // A snapshot older than the one held is stale whoever is editing: a tree
  // read or a fetch that was served before a newer one it resolved after.
  // Versions order snapshots within one lifetime of a node. A node a person
  // deletes and creates again under a fixed id (a date page, a schema) while
  // this window misses the delete starts over at version 1, and is taken once
  // its version passes the cached one or on the next load of the app.
  if (
    isDatabaseSource &&
    existingNode &&
    typeof incoming.version === 'number' &&
    typeof existingNode.version === 'number' &&
    incoming.version < existingNode.version
  ) {
    return { apply: false, notifyConflict: false };
  }

  if (!isDatabaseSource || !existingNode || !isActivelyEdited) {
    return { apply: true };
  }

  // Missing/uncomparable versions fall back to notifying (conservative).
  const incomingIsNewer =
    typeof incoming.version !== 'number' ||
    typeof existingNode.version !== 'number' ||
    incoming.version > existingNode.version;

  return { apply: false, notifyConflict: incomingIsNewer };
}

/**
 * ai-chat nodes are never "typed into" — the daemon writes the chat's
 * `turn_status` and creates the assistant reply as a message child on its own.
 * Skipping daemon broadcasts for them (via `decideRemoteUpdate`) would cause
 * version drift: the store stays at the user-send version while the daemon is
 * N+1 ahead, so the next user send hits an OCC conflict. Always accept daemon
 * updates for ai-chat EXCEPT when the incoming snapshot is a stale broadcast
 * racing a newer one.
 *
 * Staleness is decided by VERSION, the authority the daemon increments:
 *
 *   - incoming version strictly older  → stale, skip.
 *   - incoming version strictly newer  → authoritative, apply.
 *   - versions equal, pending is true  → stale, skip (see `pending` below).
 *   - versions equal (or uncomparable), pending false → apply.
 *
 * This is the same policy the OCC hydration path applies, so the two writers
 * into this store (conflict hydration and daemon broadcast) can no longer
 * disagree about which snapshot wins.
 *
 * `pending` — true when the local node has a write of its own still in
 * flight (`SimplePersistenceCoordinator.hasPending`, or the equivalent
 * point-in-time capture a caller already holds, e.g. `decideRemoteUpdate`'s
 * own `hasPending` param). A property-only optimistic write (e.g. model
 * selection) promotes its fields onto the local node immediately but does
 * NOT bump `.version` — only the write's own RPC response does, once it
 * resolves. So while that write is in flight, an incoming broadcast can
 * legitimately report the SAME version the local node is still sitting at,
 * while actually being the PRE-write snapshot arriving late (an unrelated
 * echo — e.g. the node's own creation broadcast, re-fetched unconditionally
 * — racing the in-flight write). An equal-version snapshot is therefore
 * untrusted outright whenever a local write is still outstanding. Worst case
 * this skips an equal-version snapshot that would have been a harmless no-op
 * anyway (the in-flight write's own response carries the same data) — never a
 * wrongly-applied one.
 */
export function shouldSkipStaleAiChatUpdate(
  incoming: Node,
  existingNode: Node | undefined,
  source: UpdateSource,
  pending = false
): boolean {
  if (!isA(incoming.nodeType, 'ai-chat') || source.type !== 'database' || !existingNode) {
    return false;
  }

  const incomingVersion = incoming.version;
  const existingVersion = existingNode.version;
  if (typeof incomingVersion !== 'number' || typeof existingVersion !== 'number') {
    return false;
  }
  if (incomingVersion !== existingVersion) {
    return incomingVersion < existingVersion;
  }
  return pending;
}
