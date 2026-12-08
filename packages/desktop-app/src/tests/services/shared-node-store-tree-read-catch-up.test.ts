/**
 * A tree read makes the page match the database under the node read: it
 * removes the parent links the database no longer has, and it does not
 * overwrite a node or a link that changed after the read was served.
 */

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { SharedNodeStore } from '../../lib/services/shared-node-store.svelte';
import { backendAdapter } from '../../lib/services/backend-adapter';
import { structureTree } from '../../lib/stores/reactive-structure-tree.svelte';
import { resetEventCatchUp, stampChange } from '../../lib/services/event-catch-up';
import type { ChildTreeNode, Node, NodeWithChildren } from '../../lib/types';

const makeNode = (id: string, version = 1, content = `content-${id}`): Node => ({
  lifecycleStatus: 'active',
  id,
  nodeType: 'text',
  content,
  createdAt: new Date().toISOString(),
  modifiedAt: new Date().toISOString(),
  version,
  properties: {},
  mentions: []
});

const child = (node: Node, siblingOrder: number, children: ChildTreeNode[] = []) =>
  ({ ...node, siblingOrder, children }) as ChildTreeNode;

const tree = (parent: Node, children: ChildTreeNode[]): NodeWithChildren =>
  ({ ...parent, children }) as NodeWithChildren;

describe('SharedNodeStore tree read', () => {
  let store: SharedNodeStore;

  beforeEach(() => {
    SharedNodeStore.resetInstance();
    store = SharedNodeStore.getInstance();
    structureTree.clear();
    resetEventCatchUp();
    vi.spyOn(backendAdapter, 'getMentioningContainers').mockResolvedValue([]);
  });

  afterEach(() => {
    store.clearAll();
    structureTree.clear();
    SharedNodeStore.resetInstance();
    resetEventCatchUp();
    vi.restoreAllMocks();
  });

  it('removes parent links under the node read that the database no longer has', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(
      tree(makeNode('page'), [
        child(makeNode('a'), 1, [child(makeNode('a1'), 1)]),
        child(makeNode('b'), 2)
      ])
    );
    await store.loadChildrenTree('page');
    expect(structureTree.getChildren('page')).toEqual(['a', 'b']);
    expect(structureTree.getChildren('a')).toEqual(['a1']);

    // Another writer deleted b and moved a1 away; this window missed the events.
    getTree.mockResolvedValueOnce(tree(makeNode('page'), [child(makeNode('a'), 1)]));
    await store.loadChildrenTree('page');

    expect(structureTree.getChildren('page')).toEqual(['a']);
    expect(structureTree.getChildren('a')).toEqual([]);
    expect(structureTree.getParent('b')).toBeNull();
    expect(structureTree.getParent('a1')).toBeNull();
  });

  it('keeps a child the daemon has not created yet', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValue(tree(makeNode('page'), [child(makeNode('a'), 1)]));
    await store.loadChildrenTree('page');

    // A child created in this window whose create has not gone out yet.
    structureTree.addChild({ parentId: 'page', childId: 'local', order: 2 });

    await store.loadChildrenTree('page');
    expect(structureTree.getChildren('page')).toEqual(['a', 'local']);
  });

  it('does not restore a parent link an event removed while the read was in flight', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(makeNode('page'), [child(makeNode('a'), 1), child(makeNode('b'), 2)]);
    getTree.mockResolvedValueOnce(before);
    await store.loadChildrenTree('page');

    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // The listener applies b's move under a, which the read was served before.
    stampChange('edge', 'b');
    structureTree.addChild({ parentId: 'a', childId: 'b', order: 1 });

    serve(before);
    await read;

    expect(structureTree.getChildren('page')).toEqual(['a']);
    expect(structureTree.getChildren('a')).toEqual(['b']);
  });

  it('does not overwrite a node with an older version', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(tree(makeNode('page'), [child(makeNode('a', 1, 'old'), 1)]));
    await store.loadChildrenTree('page');

    // An event brought a newer a before an older read resolved.
    store.setNode(makeNode('a', 3, 'new'), { type: 'database', reason: 'domain-event' }, true);
    getTree.mockResolvedValueOnce(tree(makeNode('page'), [child(makeNode('a', 2, 'older'), 1)]));
    await store.loadChildrenTree('page');

    expect(store.getNode('a')?.content).toBe('new');
    expect(store.getNode('a')?.version).toBe(3);
  });

  it('takes a newer version of the page node itself', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(tree(makeNode('page', 1, 'title'), []));
    await store.loadChildrenTree('page');

    getTree.mockResolvedValueOnce(tree(makeNode('page', 2, 'renamed'), []));
    await store.loadChildrenTree('page');

    expect(store.getNode('page')?.content).toBe('renamed');
  });

  it('re-reads the page backlinks', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValue(tree(makeNode('page'), []));
    await store.loadChildrenTree('page');
    expect(store.getNode('page')?.mentionedIn).toEqual([]);

    // A mention of the page written while this window missed the event.
    const mentions = vi.spyOn(backendAdapter, 'getMentioningContainers');
    mentions.mockResolvedValue([{ id: 'elsewhere', title: 'Elsewhere', nodeType: 'text' }] as never);
    await store.loadChildrenTree('page');

    expect(store.getNode('page')?.mentionedIn?.map((ref) => ref.id)).toEqual(['elsewhere']);
  });

  it('starts a fresh read after a reconnect instead of joining one served before it', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    let serveOld: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serveOld = resolve)));
    const oldRead = store.loadChildrenTree('page');

    store.markPossiblyStaleAfterReconnect();
    getTree.mockResolvedValueOnce(tree(makeNode('page'), [child(makeNode('fresh'), 1)]));
    const freshRead = store.loadChildrenTree('page');

    expect(getTree).toHaveBeenCalledTimes(2);
    await freshRead;
    serveOld(tree(makeNode('page'), []));
    await oldRead;
    expect(structureTree.getChildren('page')).toEqual(['fresh']);
  });
});
