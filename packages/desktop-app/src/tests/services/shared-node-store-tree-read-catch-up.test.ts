/**
 * A tree read makes the page match the database under the node read: it
 * removes the parent links the database no longer has, and it does not
 * overwrite a node or a link that changed after the read was served.
 */

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { SharedNodeStore } from '../../lib/services/shared-node-store.svelte';
import { SimplePersistenceCoordinator } from '../../lib/services/persistence-coordinator';
import { trackEdgeWrite, trackMoveOperation } from '../../lib/services/pending-operations';
import { backendAdapter } from '../../lib/services/backend-adapter';
import { structureTree } from '../../lib/stores/reactive-structure-tree.svelte';
import { resetEventCatchUp, stampChange } from '../../lib/services/event-catch-up';
import type { ChildTreeNode, Node, NodeWithChildren } from '../../lib/types';
import { buildNode } from '../helpers/builders';

const child = (node: Node, siblingOrder: number, children: ChildTreeNode[] = []) =>
  ({ ...node, siblingOrder, children }) as ChildTreeNode;

const tree = (parent: Node, children: ChildTreeNode[]): NodeWithChildren =>
  ({ ...parent, children }) as NodeWithChildren;

const viewer = { type: 'viewer', viewerId: 'catch-up-test' } as const;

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
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: `content-${'a'}` }), 1, [
          child(buildNode({ id: 'a1', content: `content-${'a1'}` }), 1)
        ]),
        child(buildNode({ id: 'b', content: `content-${'b'}` }), 2)
      ])
    );
    await store.loadChildrenTree('page');
    expect(structureTree.getChildren('page')).toEqual(['a', 'b']);
    expect(structureTree.getChildren('a')).toEqual(['a1']);

    // Another writer deleted b and moved a1 away; this window missed the events.
    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: `content-${'a'}` }), 1)
      ])
    );
    await store.loadChildrenTree('page');

    expect(structureTree.getChildren('page')).toEqual(['a']);
    expect(structureTree.getChildren('a')).toEqual([]);
    expect(structureTree.getParent('b')).toBeNull();
    expect(structureTree.getParent('a1')).toBeNull();
  });

  it('keeps a child the daemon has not created yet', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValue(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: `content-${'a'}` }), 1)
      ])
    );
    await store.loadChildrenTree('page');

    // A child created in this window whose create has not gone out yet.
    structureTree.addChild({ parentId: 'page', childId: 'local', order: 2 });

    await store.loadChildrenTree('page');
    expect(structureTree.getChildren('page')).toEqual(['a', 'local']);
  });

  it('does not restore a parent link an event removed while the read was in flight', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
      child(buildNode({ id: 'a', content: `content-${'a'}` }), 1),
      child(buildNode({ id: 'b', content: `content-${'b'}` }), 2)
    ]);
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
    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: 'old' }), 1)
      ])
    );
    await store.loadChildrenTree('page');

    // An event brought a newer a before an older read resolved.
    store.setNode(
      buildNode({ id: 'a', content: 'new', version: 3 }),
      { type: 'database', reason: 'domain-event' },
      true
    );
    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: 'older', version: 2 }), 1)
      ])
    );
    await store.loadChildrenTree('page');

    expect(store.getNode('a')?.content).toBe('new');
    expect(store.getNode('a')?.version).toBe(3);
  });

  it('takes a newer version of the page node itself', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(tree(buildNode({ id: 'page', content: 'title' }), []));
    await store.loadChildrenTree('page');

    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: 'renamed', version: 2 }), [])
    );
    await store.loadChildrenTree('page');

    expect(store.getNode('page')?.content).toBe('renamed');
  });

  it('re-reads the page backlinks', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValue(tree(buildNode({ id: 'page', content: `content-${'page'}` }), []));
    await store.loadChildrenTree('page');
    expect(store.getNode('page')?.mentionedIn).toEqual([]);

    // A mention of the page written while this window missed the event.
    const mentions = vi.spyOn(backendAdapter, 'getMentioningContainers');
    mentions.mockResolvedValue([
      { id: 'elsewhere', title: 'Elsewhere', nodeType: 'text' }
    ] as never);
    await store.loadChildrenTree('page');

    expect(store.getNode('page')?.mentionedIn?.map((ref) => ref.id)).toEqual(['elsewhere']);
  });

  it('keeps a child this window created while the read was in flight', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: `content-${'a'}` }), 1)
      ])
    );
    await store.loadChildrenTree('page');

    // A read served before this window's create of `mine` committed.
    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // The create settles before the read lands; the daemon sends this window
    // no event for it.
    vi.spyOn(backendAdapter, 'createNode').mockResolvedValueOnce({ id: 'mine', placement: null });
    structureTree.addChild({ parentId: 'page', childId: 'mine', order: 2 });
    store.setNode(buildNode({ id: 'mine', content: `content-${'mine'}` }), viewer);
    await store.flushAllPendingSaves(3000);

    serve(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: `content-${'a'}` }), 1)
      ])
    );
    await read;

    expect(structureTree.getChildren('page')).toEqual(['a', 'mine']);
  });

  it('still corrects a node whose content this window saved during the read', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: `content-${'a'}` }), 1),
        child(buildNode({ id: 'b', content: `content-${'b'}` }), 2)
      ])
    );
    await store.loadChildrenTree('page');

    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // A content save of b settles mid-read. Another window moved b off the
    // page while this one was disconnected; the read must still remove it.
    const save = SimplePersistenceCoordinator.getInstance().persist('b', async () => {}, {
      mode: 'immediate'
    });
    await save.promise;

    serve(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'a', content: `content-${'a'}` }), 1)
      ])
    );
    await read;

    expect(structureTree.getChildren('page')).toEqual(['a']);
  });

  it('does not restore a node this window is deleting', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
      child(buildNode({ id: 'a', content: `content-${'a'}` }), 1),
      child(buildNode({ id: 'b', content: `content-${'b'}` }), 2)
    ]);
    getTree.mockResolvedValueOnce(before);
    await store.loadChildrenTree('page');

    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    let finishDelete: () => void = () => {};
    vi.spyOn(backendAdapter, 'deleteNode').mockReturnValueOnce(
      new Promise((resolve) => (finishDelete = () => resolve({ existed: true, deleted_count: 1 })))
    );
    structureTree.removeChild({ parentId: 'page', childId: 'b', order: 0 });
    store.deleteNode('b', viewer);

    serve(before);
    await read;

    expect(store.getNode('b')).toBeUndefined();
    expect(structureTree.getChildren('page')).toEqual(['a']);

    // A read that began before the delete and lands after it settled.
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const second = store.loadChildrenTree('page');
    finishDelete();
    await store.flushAllPendingSaves(3000);
    serve(before);
    await second;

    expect(store.getNode('b')).toBeUndefined();
    expect(structureTree.getChildren('page')).toEqual(['a']);
  });

  it('leaves the children a transfer moved while the read was in flight', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
      child(buildNode({ id: 'a', content: `content-${'a'}` }), 1),
      child(buildNode({ id: 'b', content: `content-${'b'}` }), 2)
    ]);
    getTree.mockResolvedValueOnce(before);
    await store.loadChildrenTree('page');

    let serve: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const read = store.loadChildrenTree('page');

    // Enter in an expanded parent or an outdent hands b to a.
    structureTree.moveInMemoryRelationship('page', 'a', 'b', 1);
    let finishTransfer: () => void = () => {};
    const transfer = new Promise<void>((resolve) => (finishTransfer = resolve));
    trackEdgeWrite(['b'], transfer);

    // Lands while the transfer is in flight, and again after it settled.
    serve(before);
    await read;
    expect(structureTree.getChildren('a')).toEqual(['b']);

    getTree.mockReturnValueOnce(new Promise((resolve) => (serve = resolve)));
    const second = store.loadChildrenTree('page');
    finishTransfer();
    await transfer;
    await Promise.resolve();
    serve(before);
    await second;

    expect(structureTree.getChildren('page')).toEqual(['a']);
    expect(structureTree.getChildren('a')).toEqual(['b']);
  });

  it('leaves a node where this window moved it while the read was in flight', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
      child(buildNode({ id: 'a', content: `content-${'a'}` }), 1),
      child(buildNode({ id: 'b', content: `content-${'b'}` }), 2)
    ]);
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

    serve(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'x', content: `content-${'x'}` }), 1)
      ])
    );
    await read;

    expect(structureTree.getChildren('page')).toEqual(['x']);
  });

  it('returns what the store holds, not a node deleted during the read', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    const before = tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
      child(buildNode({ id: 'a', content: `content-${'a'}` }), 1),
      child(buildNode({ id: 'b', content: `content-${'b'}` }), 2)
    ]);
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

  it('keeps a newer node when an older snapshot carries another creation time', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    // A node this window created holds its own clock's creation time.
    const local = {
      ...buildNode({ id: 'd', content: 'newer', version: 5 }),
      createdAt: new Date().toISOString()
    };
    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [child(local, 1)])
    );
    await store.loadChildrenTree('page');

    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'd', content: 'older', version: 4 }), 1)
      ])
    );
    await store.loadChildrenTree('page');

    expect(store.getNode('d')?.content).toBe('newer');
  });

  it('starts a fresh read after a reconnect instead of joining one served before it', async () => {
    const getTree = vi.spyOn(backendAdapter, 'getChildrenTree');
    let serveOld: (t: NodeWithChildren) => void = () => {};
    getTree.mockReturnValueOnce(new Promise((resolve) => (serveOld = resolve)));
    const oldRead = store.loadChildrenTree('page');

    store.markPossiblyStaleAfterReconnect();
    getTree.mockResolvedValueOnce(
      tree(buildNode({ id: 'page', content: `content-${'page'}` }), [
        child(buildNode({ id: 'fresh', content: `content-${'fresh'}` }), 1)
      ])
    );
    const freshRead = store.loadChildrenTree('page');

    expect(getTree).toHaveBeenCalledTimes(2);
    await freshRead;
    serveOld(tree(buildNode({ id: 'page', content: `content-${'page'}` }), []));
    await oldRead;
    expect(structureTree.getChildren('page')).toEqual(['fresh']);
  });
});
