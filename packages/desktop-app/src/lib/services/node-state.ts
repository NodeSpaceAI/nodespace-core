/**
 * Node state: the daemon-confirmed value of each node and this client's
 * unacknowledged edits, held apart ([The node store keeps confirmed and pending
 * state apart](nodespace://fe3566ae-281c-494c-b5bd-ae77dc03c6e1)).
 *
 * - `confirmed` holds each node as the daemon last reported it. It is written
 *   only through `applyConfirmed`, from daemon replies and daemon events, under
 *   one version rule: an incoming node replaces the held one unless its version
 *   is lower.
 * - `pending` holds, per node, the ordered patches this client has applied
 *   locally and the daemon has not yet acknowledged. A patch leaves only
 *   through `dropPatch`, when its write is acknowledged or fails.
 * - `overlay` is what a reader sees: confirmed with every pending patch applied
 *   in order, so for each field the newest patch that sets it wins and every
 *   other field shows the confirmed value. Dropping a patch is therefore the
 *   whole of a rollback.
 *
 * The module is plain data: no reactivity, no focus, no persistence.
 */

import type { Node } from '$lib/types';
import { mergeProperties, promoteTypedFields } from './node-normalize';

/** An unacknowledged local edit to one node. */
export interface Patch {
  /** The fields the edit sets. `version` is the daemon's and is never patched. */
  readonly changes: Partial<Node>;
  /** `changes.properties` replaces the properties instead of merging into them. */
  readonly replaceProperties: boolean;
  /**
   * A local-only edit: no write carries it, so no acknowledgement will drop it
   * (a title preview, a mirror of a move the daemon performs on its own). The
   * next newer node the daemon reports for the same id supersedes it and drops it.
   */
  readonly localOnly: boolean;
}

/** A node's state taken out of the model, to put back unchanged. */
export interface Detached {
  confirmed: Node | undefined;
  patches: Patch[];
}

/** What `applyConfirmed` did with an incoming node. */
export interface ConfirmedResult {
  /** The incoming node became the confirmed value. */
  applied: boolean;
  /**
   * Fields a pending patch sets that the incoming node changed to a different
   * value than the confirmed one it replaced. Empty when nothing conflicts.
   * A property is named `properties.<key>`.
   */
  conflictingFields: string[];
  /** The incoming version is strictly newer than the confirmed one it replaced. */
  newer: boolean;
}

function sameValue(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (typeof a !== 'object' || typeof b !== 'object' || a === null || b === null) return false;
  return JSON.stringify(a) === JSON.stringify(b);
}

export class NodeState {
  private readonly confirmed = new Map<string, Node>();
  private readonly pending = new Map<string, Patch[]>();

  /** The node as the daemon last reported it. */
  getConfirmed(nodeId: string): Node | undefined {
    return this.confirmed.get(nodeId);
  }

  /** Whether the node has a confirmed value or any pending patch. */
  has(nodeId: string): boolean {
    return this.confirmed.has(nodeId) || this.pending.has(nodeId);
  }

  /**
   * Take a node the daemon reported (a write's reply, a fetch, a tree load, a
   * conflict payload, an event). The version rule: a node with a lower version
   * than the confirmed one is dropped; an equal or higher one replaces it.
   * A node without a comparable version replaces it.
   *
   * A newer node also supersedes the local-only patches, unless `supersedesLocalOnly` is
   * false: a caller that builds the node from a reply carrying only some fields (a typed
   * update's reply) passes false, so a preview of a field the reply did not carry stays.
   */
  applyConfirmed(incoming: Node, supersedesLocalOnly = true): ConfirmedResult {
    const held = this.confirmed.get(incoming.id);
    if (
      held &&
      typeof incoming.version === 'number' &&
      typeof held.version === 'number' &&
      incoming.version < held.version
    ) {
      return { applied: false, conflictingFields: [], newer: false };
    }
    const newer =
      !held ||
      typeof incoming.version !== 'number' ||
      typeof held.version !== 'number' ||
      incoming.version > held.version;
    const conflictingFields = held ? this.conflicts(held, incoming) : [];
    this.confirmed.set(incoming.id, incoming);
    if (newer && supersedesLocalOnly) this.dropLocalOnly(incoming.id);
    return { applied: true, conflictingFields, newer };
  }

  /**
   * A local-only patch is never acknowledged, so one that a newer local-only patch sets
   * over entirely (a title preview, once per keystroke) is dropped, or the list would
   * grow with every write. Patches that merge `properties` are kept: a partial merge is
   * not set over by a later one.
   */
  private dropSubsumedLocalOnly(nodeId: string, newer: Patch): void {
    const list = this.pending.get(nodeId);
    if (!list || 'properties' in newer.changes) return;
    const newerKeys = new Set(Object.keys(newer.changes));
    const kept = list.filter(
      (patch) =>
        !(
          patch.localOnly &&
          !('properties' in patch.changes) &&
          Object.keys(patch.changes).every((key) => key === 'modifiedAt' || newerKeys.has(key))
        )
    );
    if (kept.length === 0) this.pending.delete(nodeId);
    else this.pending.set(nodeId, kept);
  }

  private dropLocalOnly(nodeId: string): void {
    const list = this.pending.get(nodeId);
    if (!list) return;
    const kept = list.filter((patch) => !patch.localOnly);
    if (kept.length === 0) this.pending.delete(nodeId);
    else this.pending.set(nodeId, kept);
  }

  private conflicts(held: Node, incoming: Node): string[] {
    const patches = this.pending.get(incoming.id);
    if (!patches) return [];
    const heldRec = held as unknown as Record<string, unknown>;
    const incomingRec = incoming as unknown as Record<string, unknown>;
    const fields = new Set<string>();
    for (const patch of patches) {
      if (patch.localOnly) continue;
      for (const key of Object.keys(patch.changes)) {
        if (key === 'modifiedAt' || key === 'version') continue;
        if (key === 'properties') {
          const patched = patch.changes.properties ?? {};
          for (const prop of Object.keys(patched)) {
            if (!sameValue(held.properties?.[prop], incoming.properties?.[prop])) {
              fields.add(`properties.${prop}`);
            }
          }
          continue;
        }
        if (!sameValue(heldRec[key], incomingRec[key])) fields.add(key);
      }
    }
    return [...fields];
  }

  /** Add an unacknowledged local edit. */
  addPatch(
    nodeId: string,
    changes: Partial<Node>,
    options: { replaceProperties?: boolean; localOnly?: boolean } = {}
  ): Patch {
    const patch: Patch = {
      changes,
      replaceProperties: options.replaceProperties ?? false,
      localOnly: options.localOnly ?? false
    };
    if (patch.localOnly) this.dropSubsumedLocalOnly(nodeId, patch);
    const list = this.pending.get(nodeId);
    if (list) list.push(patch);
    else this.pending.set(nodeId, [patch]);
    return patch;
  }

  /** Remove a patch once its write is acknowledged or has failed. */
  dropPatch(nodeId: string, patch: Patch): void {
    const list = this.pending.get(nodeId);
    if (!list) return;
    const index = list.indexOf(patch);
    if (index === -1) return;
    list.splice(index, 1);
    if (list.length === 0) this.pending.delete(nodeId);
  }

  /** The node's pending patches, oldest first. */
  getPatches(nodeId: string): readonly Patch[] {
    return this.pending.get(nodeId) ?? [];
  }

  hasPatches(nodeId: string): boolean {
    return this.pending.has(nodeId);
  }

  /** Take a node's confirmed value and patches out, leaving nothing behind. */
  detach(nodeId: string): Detached {
    const detached = { confirmed: this.confirmed.get(nodeId), patches: [...this.getPatches(nodeId)] };
    this.remove(nodeId);
    return detached;
  }

  /** Put back what `detach` took. */
  reattach(nodeId: string, detached: Detached): void {
    if (detached.confirmed) this.confirmed.set(nodeId, detached.confirmed);
    if (detached.patches.length > 0) this.pending.set(nodeId, [...detached.patches]);
  }

  /** Forget a node: its confirmed value and its patches. */
  remove(nodeId: string): void {
    this.confirmed.delete(nodeId);
    this.pending.delete(nodeId);
  }

  clear(): void {
    this.confirmed.clear();
    this.pending.clear();
  }

  /**
   * What a reader sees: confirmed with the pending patches applied in order.
   * A node with patches and no confirmed value (created here, not yet
   * acknowledged) is built from its patches alone. With `only`, the node
   * as of the newest of those patches: later patches do not apply.
   */
  overlay(nodeId: string, only?: readonly Patch[]): Node | undefined {
    const base = this.confirmed.get(nodeId);
    const held = this.pending.get(nodeId);
    // `only` names the patches of one write; the state that write sent is every patch up
    // to and including the last of them.
    const patches =
      only && held
        ? held.slice(0, Math.max(...only.map((patch) => held.indexOf(patch))) + 1)
        : held;
    if (!patches || patches.length === 0) return base;

    let result = (base ? { ...base } : {}) as Node;
    for (const patch of patches) {
      const { properties, ...rest } = patch.changes;
      // The daemon's version is never patched; a node created here and not yet
      // confirmed carries the version it was created with.
      if (base) delete (rest as Partial<Node>).version;
      result = { ...result, ...rest } as Node;
      if (properties) {
        const merged = patch.replaceProperties
          ? properties
          : mergeProperties(result.properties, properties);
        result = {
          ...result,
          properties: merged,
          ...promoteTypedFields(result.nodeType, properties, merged)
        };
      }
    }
    return result;
  }
}
