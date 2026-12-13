/**
 * The write queue of typed-field edits: patches written optimistically and not yet sent.
 *
 * It belongs to the persistence side of the node store ([The node store keeps confirmed and
 * pending state apart](nodespace://fe3566ae-281c-494c-b5bd-ae77dc03c6e1)): it orders what
 * the next write for a node carries, and holds no node data. Each entry is a list of
 * references to patches held by the data module, not a second copy of their values.
 * Whichever write for the node runs next (typed, generic or batch) sends the fields of every
 * patch queued here first, so a typed write superseded while queued in the coordinator does
 * not lose its fields.
 */

import type { Patch } from './node-state';
import type { UpdateSource, UpdateOptions } from '$lib/types/update-protocol';

/** Core node types with typed fields and a typed backend update. */
export type TypedNodeType =
  | 'task'
  | 'issue'
  | 'person'
  | 'project'
  | 'software-project'
  | 'collection'
  | 'spec'
  | 'decision'
  | 'skill'
  | 'database-settings'
  | 'query'
  | 'play';

/**
 * The patches of typed writes staged for a node but not yet sent, with the callbacks of every
 * write that staged them, settled by whichever write ends up sending their fields.
 */
export interface PendingTypedWrite {
  nodeType: TypedNodeType;
  /** Source of the latest staging write, for failure notifications. */
  source: UpdateSource;
  /** The patches whose fields the next send carries, oldest first. */
  patches: Patch[];
  callbacks: Array<Pick<UpdateOptions, 'onPersistSuccess' | 'onPersistError'>>;
}

export class TypedWriteQueue {
  private readonly queued = new Map<string, PendingTypedWrite>();

  get(nodeId: string): PendingTypedWrite | undefined {
    return this.queued.get(nodeId);
  }

  set(nodeId: string, pending: PendingTypedWrite): void {
    this.queued.set(nodeId, pending);
  }

  delete(nodeId: string): void {
    this.queued.delete(nodeId);
  }

  clear(): void {
    this.queued.clear();
  }

  /** Queue `patch` behind what the node already has queued, keeping every caller's callbacks. */
  stage(
    nodeId: string,
    nodeType: TypedNodeType,
    source: UpdateSource,
    patch: Patch,
    callbacks: Pick<UpdateOptions, 'onPersistSuccess' | 'onPersistError'>
  ): void {
    const pending = this.queued.get(nodeId) ?? { nodeType, source, patches: [], callbacks: [] };
    pending.patches.push(patch);
    pending.source = source;
    if (callbacks.onPersistSuccess || callbacks.onPersistError) pending.callbacks.push(callbacks);
    this.queued.set(nodeId, pending);
  }
}
