/**
 * RowNode - the reactive reads a node component makes about its own node.
 *
 * Every field is a `$derived` of the store by id, so a component depends on its own
 * node only: editing another node re-evaluates nothing here. There is no copy of the
 * node to keep in step with the store. See row-node-read.ts for how an unsaved
 * placeholder row reads.
 *
 * A row builds one RowNode: NodeRow builds it and provides it to the node component it
 * renders, which takes it with `rowNodeFor` instead of building a second one. A node
 * component mounted outside a row builds its own.
 */

import { getContext, setContext } from 'svelte';
import type { Node } from '$lib/types';
import { extractNodeMetadata } from '$lib/design/components/schema-field-update';
import { outlineChildIds, readRowNode } from '$lib/design/components/row-node-read';

export class RowNode {
  /** The id the reads are made by. */
  readonly id: string;
  /** The node as the store holds it (the blank text node for an unsaved placeholder). */
  readonly node: Node;
  readonly content: string;
  readonly nodeType: string;
  /** Child rows of this node, for the has-children styling and the chevron. */
  readonly children: string[];
  /** Type-specific metadata the plugin derives from the node's properties. */
  readonly metadata: Record<string, unknown>;

  constructor(getId: () => string) {
    this.id = $derived(getId());
    this.node = $derived(readRowNode(this.id));
    this.content = $derived(this.node.content);
    this.nodeType = $derived(this.node.nodeType);
    this.children = $derived(outlineChildIds(this.id));
    this.metadata = $derived(extractNodeMetadata(this.node));
  }
}

const ROW_NODE_KEY = Symbol('row-node');

/** NodeRow hands its RowNode to the node component it renders. Call during component init. */
export function provideRowNode(row: RowNode): void {
  setContext(ROW_NODE_KEY, row);
}

/**
 * The RowNode a node component reads its node through. Inside NodeRow, rendering the
 * row's own node, it is the row's RowNode; anywhere else (a component mounted on its
 * own, or one nested in a row for another node) it is a new one. Call during component
 * init. NodeRow re-mounts its node component when the row's id changes, so the id
 * matched here stays the component's id.
 */
export function rowNodeFor(getId: () => string): RowNode {
  const provided = getContext<RowNode | undefined>(ROW_NODE_KEY);
  return provided && provided.id === getId() ? provided : new RowNode(getId);
}
