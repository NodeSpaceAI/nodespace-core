/**
 * A tree read makes the page match the database under the node read: it
 * removes the parent links the database no longer has, and it does not
 * overwrite a node or a link that changed after the read was served.
 */

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import {
  SharedNodeStore,
  SimplePersistenceCoordinator
} from '../../lib/services/shared-node-store.svelte';
import { trackMoveOperation } from '../../lib/services/pending-operations';
import { backendAdapter } from '../../lib/services/backend-adapter';
import { structureTree } from '../../lib/stores/reactive-structure-tree.svelte';
import { resetEventCatchUp, stampChange } from '../../lib/services/event-catch-up';
import type { ChildTreeNode, Node, NodeWithChildren } from '../../lib/types';

const makeNode = (id: string, version = 1, content = `content-${id}`): Node => ({
  lifecycleStatus: 'active',
  id,
  nodeType: 'text',
  content,
  createdAt: '2026-01-01T00:00:00.000Z',
  modifiedAt: '2026-01-01T00:00:00.000Z',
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

  it('keeps a child this window created while the read was in flight', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(tree(makeNode('page'), [child(makeNode('a'), 1)]));
    await store.loadChildrenTree('page');

    // A read served before this window's create of `mine` committed.
    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // The create: the edge is added at once, and the write settles before the
    // read lands. The daemon sends this window no event for it.
    store.setNode(makeNode('mine'), { type: 'database', reason: 'create-reply' }, true);
    structureTree.addChild({ parentId: 'page', childId: 'mine', order: 2 });
    let finishWrite: () => void = () => {};
    const write = SimplePersistenceCoordinator.getInstance().persist(
      'mine',
      () => new Promise<void>((resolve) => (finishWrite = resolve)),
      { mode: 'immediate' }
    );
    await Promise.resolve();
    finishWrite();
    await write.promise;

    serve(tree(makeNode('page'), [child(makeNode('a'), 1)]));
    await read;

    expect(structureTree.getChildren('page')).toEqual(['a', 'mine']);
  });

  it('leaves a node where this window moved it while the read was in flight', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(makeNode('page'), [child(makeNode('a'), 1), child(makeNode('b'), 2)]);
    getTree.mockResolvedValueOnce(before);
    await store.loadChildrenTree('page');

    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // An indent of b under a, which settles before the read lands.
    await trackMoveOperation('b', async () => {
      structureTree.moveInMemoryRelationship('page', 'a', 'b', 1);
    });

    serve(before);
    await read;

    expect(structureTree.getChildren('page')).toEqual(['a']);
    expect(structureTree.getChildren('a')).toEqual(['b']);
  });

  it('places a child another writer updated during the first read of the page', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // node:updated for x arrives while the read is in flight.
    stampChange('node', 'x');

    serve(tree(makeNode('page'), [child(makeNode('x'), 1)]));
    await read;

    expect(structureTree.getChildren('page')).toEqual(['x']);
  });

  it('returns what the store holds, not a node deleted during the read', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(makeNode('page'), [child(makeNode('a'), 1), child(makeNode('b'), 2)]);
    getTree.mockResolvedValueOnce(before);
    await store.loadChildrenTree('page');

    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // node:deleted for b, as the listener applies it.
    stampChange('node', 'b');
    stampChange('edge', 'b');
    store.deleteNode('b', { type: 'database', reason: 'domain-event' }, true);

    serve(before);
    const returned = await read;

    // The viewer hands these to initializeNodes, which would put b back.
    expect(returned.map((node) => node.id)).not.toContain('b');
    expect(store.getNode('b')).toBeUndefined();
  });

  it('takes a node created again under its id at a lower version', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(tree(makeNode('page'), [child(makeNode('d', 5, 'old'), 1)]));
    await store.loadChildrenTree('page');

    // d was deleted and created again (the delete event was missed): a new
    // lifetime starts over at version 1.
    const recreated = { ...makeNode('d', 1, 'new'), createdAt: '2027-01-01T00:00:00.000Z' };
    getTree.mockResolvedValueOnce(tree(makeNode('page'), [child(recreated, 1)]));
    await store.loadChildrenTree('page');

    expect(store.getNode('d')?.content).toBe('new');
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
