/**
 * RowNode - the reactive reads a node component makes about its own node.
 *
 * Every field is a `$derived` of the store by id, so a component depends on its own
 * node only: editing another node re-evaluates nothing here. There is no copy of the
 * node to keep in step with the store. See row-node-read.ts for how an unsaved
 * placeholder row reads.
 */

import type { Node } from '$lib/types';
import { extractNodeMetadata } from '$lib/design/components/schema-field-update';
import { outlineChildIds, readRowNode } from '$lib/design/components/row-node-read';

export class RowNode {
  /** The node as the store holds it (the blank text node for an unsaved placeholder). */
  readonly node: Node;
  readonly content: string;
  readonly nodeType: string;
  /** Child rows of this node, for the has-children styling and the chevron. */
  readonly children: string[];
  /** Type-specific metadata the plugin derives from the node's properties. */
  readonly metadata: Record<string, unknown>;

  constructor(getId: () => string) {
    this.node = $derived(readRowNode(getId()));
    this.content = $derived(this.node.content);
    this.nodeType = $derived(this.node.nodeType);
    this.children = $derived(outlineChildIds(getId()));
    this.metadata = $derived(extractNodeMetadata(this.node));
  }
}
