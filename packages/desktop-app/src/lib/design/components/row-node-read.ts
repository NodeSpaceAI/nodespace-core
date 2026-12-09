/**
 * Where an outline row gets its node from.
 *
 * A row, and every node wrapper inside it, reads its node from the store by id. One
 * case has no stored node: the blank row of an empty page, which the viewer shows
 * before the user types anything and promotes into a stored node on the first
 * keystroke (see base-node-viewer.svelte). That row reads as an empty text node,
 * and `blankRowNode` is the only definition of it: the same function builds the
 * node the viewer stores on promotion, so what a placeholder row reads and what it
 * becomes cannot drift apart.
 *
 * Kept in this module, not in the viewer, so the wrappers can read a placeholder
 * without the viewer handing them a copy of the node.
 */

import type { Node } from '$lib/types';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { isOwnedByParentViewer } from '$lib/types/core-node-types';

/** The empty text node an unsaved placeholder row reads as, and is promoted from. */
export function blankRowNode(id: string): Node {
  const now = new Date().toISOString();
  return {
    id,
    lifecycleStatus: 'active',
    nodeType: 'text',
    content: '',
    createdAt: now,
    modifiedAt: now,
    version: 1,
    properties: {},
    mentions: []
  };
}

/** The stored node for `nodeId`; the blank placeholder node when the store has none. */
export function readRowNode(nodeId: string): Node {
  return sharedNodeStore.getNode(nodeId) ?? blankRowNode(nodeId);
}

/**
 * The children of an outline row that are themselves outline rows. A child
 * whose type is owned by its parent's viewer (a chat's `ai-chat-message`s,
 * shown by the chat viewer) is never listed: a chat row in a page neither
 * unfolds its messages nor shows an expand control for them.
 *
 * It reads each child's type, not the child node, so editing a child's content
 * does not re-run a derivation of its parent's children.
 */
export function outlineChildIds(parentId: string): string[] {
  return structureTree.getChildren(parentId).filter((id) => {
    const childType = sharedNodeStore.getNodeType(id);
    return childType === undefined || !isOwnedByParentViewer(childType);
  });
}
