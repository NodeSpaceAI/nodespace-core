/**
 * NodeType conversions and conflicts, seen through what the store sends to the
 * backend and what it shows the user:
 * - a conversion (text <-> header) is written to the backend in one update that
 *   carries the new type, its properties and the content together, and raises no
 *   conflict notification;
 * - a write the backend rejects as a version conflict raises one version-mismatch
 *   notification and leaves the store holding the server's node, for a conversion
 *   and for a plain edit alike.
 */

import { describe, it, expect, beforeEach, afterEach, vi, type MockInstance } from 'vitest';
import { SharedNodeStore } from '../../lib/services/shared-node-store.svelte';
import { backendAdapter } from '../../lib/services/backend-adapter';
import { conflictNotifications } from '../../lib/stores/conflict-notifications.svelte';
import type { Node } from '../../lib/types';
import type { UpdateSource } from '../../lib/types/update-protocol';
import { buildNode } from '../helpers/builders';

describe('NodeType conversion and conflict detection', () => {
  let store: SharedNodeStore;
  let updateSpy: MockInstance<typeof backendAdapter.updateNode>;

  const viewer1Source: UpdateSource = { type: 'viewer', viewerId: 'viewer-1' };
  const viewer2Source: UpdateSource = { type: 'viewer', viewerId: 'viewer-2' };
  const seedSource: UpdateSource = { type: 'database', reason: 'seed' };

  /** The backend accepts every write and answers with the node it now holds. */
  function acceptWrites(): void {
    updateSpy.mockImplementation((async (id: string, version: number, update: Partial<Node>) => ({
      ...(store.getNode(id) as Node),
      ...update,
      version: version + 1
    })) as never);
  }

  function versionConflict(current: Node) {
    return {
      message: 'Version conflict',
      code: 'VERSION_CONFLICT' as const,
      details: 'Aborted',
      conflictData: {
        node_id: current.id,
        expected: 1,
        actual: current.version,
        current_node: current
      }
    };
  }

  /** Every update sent to the backend for one node, in order. */
  function sentFor(id: string): Array<{ version: number; update: Partial<Node> }> {
    return updateSpy.mock.calls
      .filter(([nodeId]) => nodeId === id)
      .map(([, version, update]) => ({
        version: version as number,
        update: update as Partial<Node>
      }));
  }

  /** Sends every write still waiting on its debounce, then lets replies land. */
  async function settle(): Promise<void> {
    await store.flushAllPendingSaves();
    await new Promise((resolve) => setTimeout(resolve, 20));
  }

  beforeEach(() => {
    SharedNodeStore.resetInstance();
    store = SharedNodeStore.getInstance();
    conflictNotifications.dismissAll();
    updateSpy = vi.spyOn(backendAdapter, 'updateNode');
    acceptWrites();
  });

  afterEach(() => {
    store.clearAll();
    SharedNodeStore.resetInstance();
    conflictNotifications.dismissAll();
    vi.restoreAllMocks();
  });

  describe('conversions', () => {
    it('writes a text to header conversion as one update with type, properties and content together', async () => {
      store.setNode(buildNode({ id: 'n1', content: '', version: 3 }), seedSource);

      store.updateNode('n1', { content: '##' }, viewer1Source);
      store.updateNode(
        'n1',
        { content: '## ', nodeType: 'header', properties: { headerLevel: 2 } },
        viewer1Source
      );
      await settle();

      const conversion = sentFor('n1').find((s) => s.update.nodeType === 'header');
      expect(conversion?.update).toEqual({
        nodeType: 'header',
        properties: { headerLevel: 2 },
        content: '## '
      });
      expect(store.getNode('n1')).toMatchObject({
        nodeType: 'header',
        content: '## ',
        properties: { headerLevel: 2 }
      });
      expect(conflictNotifications.notifications).toHaveLength(0);
    });

    it('writes each rapid update against the version the previous write returned', async () => {
      store.setNode(buildNode({ id: 'n2', content: '', version: 3 }), seedSource);

      store.updateNode('n2', { content: '##' }, viewer1Source);
      store.updateNode(
        'n2',
        { content: '## ', nodeType: 'header', properties: { headerLevel: 2 } },
        viewer1Source
      );
      await settle();

      expect(sentFor('n2').map((s) => s.version)).toEqual([3, 4]);
    });

    it('converts header to text and clears the header properties', async () => {
      store.setNode(
        buildNode({
          id: 'n3',
          nodeType: 'header',
          content: '## Hello',
          properties: { headerLevel: 2 }
        }),
        seedSource
      );

      store.updateNode('n3', { content: '##Hello' }, viewer1Source);
      store.updateNode('n3', { content: 'Hello', nodeType: 'text', properties: {} }, viewer1Source);
      await settle();

      expect(store.getNode('n3')).toMatchObject({
        nodeType: 'text',
        content: 'Hello',
        properties: {}
      });
      const conversion = sentFor('n3').find((s) => s.update.nodeType === 'text');
      expect(conversion?.update).toEqual({ nodeType: 'text', properties: {}, content: 'Hello' });
      expect(conflictNotifications.notifications).toHaveLength(0);
    });

    it('keeps typing after a conversion on the converted node', async () => {
      store.setNode(buildNode({ id: 'n4', content: '', version: 1 }), seedSource);

      store.updateNode('n4', { content: '##' }, viewer1Source);
      await new Promise((resolve) => setTimeout(resolve, 10));
      store.updateNode(
        'n4',
        { content: '## ', nodeType: 'header', properties: { headerLevel: 2 } },
        viewer1Source
      );
      await new Promise((resolve) => setTimeout(resolve, 10));
      store.updateNode('n4', { content: '## Test' }, viewer1Source);
      await settle();

      expect(store.getNode('n4')).toMatchObject({ nodeType: 'header', content: '## Test' });
      expect(sentFor('n4').at(-1)?.update).toMatchObject({ content: '## Test' });
      expect(conflictNotifications.notifications).toHaveLength(0);
    });

    it('ends on the last conversion when text and header alternate', async () => {
      store.setNode(buildNode({ id: 'n5', content: '' }), seedSource);

      store.updateNode(
        'n5',
        { content: '## A', nodeType: 'header', properties: { headerLevel: 2 } },
        viewer1Source
      );
      store.updateNode('n5', { content: 'A', nodeType: 'text', properties: {} }, viewer1Source);
      store.updateNode(
        'n5',
        { content: '### A', nodeType: 'header', properties: { headerLevel: 3 } },
        viewer1Source
      );
      await settle();

      expect(store.getNode('n5')).toMatchObject({
        nodeType: 'header',
        content: '### A',
        properties: { headerLevel: 3 }
      });
      expect(sentFor('n5').at(-1)?.update).toMatchObject({
        nodeType: 'header',
        properties: { headerLevel: 3 }
      });
      expect(conflictNotifications.notifications).toHaveLength(0);
    });

    it('converts without touching the content when only the type changes', async () => {
      store.setNode(buildNode({ id: 'n6', content: '## Already formatted' }), seedSource);

      store.updateNode('n6', { nodeType: 'header', properties: { headerLevel: 2 } }, viewer1Source);
      await settle();

      expect(store.getNode('n6')).toMatchObject({
        nodeType: 'header',
        content: '## Already formatted'
      });
      expect(sentFor('n6')).toHaveLength(1);
      expect(sentFor('n6')[0].update).toEqual({
        nodeType: 'header',
        properties: { headerLevel: 2 }
      });
    });

    it('writes a conversion for every node when many convert at once', async () => {
      const ids = Array.from({ length: 20 }, (_, i) => `bulk-${i}`);
      for (const id of ids) store.setNode(buildNode({ id, content: '' }), seedSource);

      for (const id of ids) {
        store.updateNode(
          id,
          { content: '## Test', nodeType: 'header', properties: { headerLevel: 2 } },
          viewer1Source
        );
      }
      await settle();

      for (const id of ids) {
        expect(store.getNode(id)?.nodeType).toBe('header');
        expect(sentFor(id).at(-1)?.update).toMatchObject({
          nodeType: 'header',
          content: '## Test'
        });
      }
      expect(conflictNotifications.notifications).toHaveLength(0);
    });
  });

  describe('concurrent edits from two viewers', () => {
    it('keeps the later edit locally and writes it last', async () => {
      store.setNode(buildNode({ id: 'c1', content: 'Original' }), seedSource);

      store.updateNode('c1', { content: 'Viewer 1 edit' }, viewer1Source);
      store.updateNode('c1', { content: 'Viewer 2 edit' }, viewer2Source);
      await settle();

      expect(store.getNode('c1')?.content).toBe('Viewer 2 edit');
      expect(sentFor('c1').at(-1)?.update).toMatchObject({ content: 'Viewer 2 edit' });
    });

    it('keeps the later property change locally and writes it last', async () => {
      store.setNode(
        buildNode({ id: 'c2', content: 'Test', properties: { customProp: 'value1' } }),
        seedSource
      );

      store.updateNode('c2', { properties: { customProp: 'viewer1-change' } }, viewer1Source);
      store.updateNode('c2', { properties: { customProp: 'viewer2-change' } }, viewer2Source);
      await settle();

      expect(store.getNode('c2')?.properties.customProp).toBe('viewer2-change');
      expect(sentFor('c2').at(-1)?.update).toMatchObject({
        properties: { customProp: 'viewer2-change' }
      });
    });

    it('lets a content edit that follows a conversion keep the converted type', async () => {
      store.setNode(buildNode({ id: 'c3', content: 'Test' }), seedSource);

      store.updateNode(
        'c3',
        { content: '## Test', nodeType: 'header', properties: { headerLevel: 2 } },
        viewer1Source
      );
      store.updateNode('c3', { content: 'Test Modified' }, viewer2Source);
      await settle();

      expect(store.getNode('c3')).toMatchObject({
        nodeType: 'header',
        content: 'Test Modified',
        properties: { headerLevel: 2 }
      });
    });
  });

  describe('version conflicts reported by the backend', () => {
    it('raises one version-mismatch notification and takes the server node when a plain edit conflicts', async () => {
      const server = buildNode({ id: 'v1', content: 'server edit', version: 2 });
      store.setNode(buildNode({ id: 'v1', content: 'Original', version: 1 }), seedSource);
      updateSpy.mockRejectedValueOnce(versionConflict(server));

      store.updateNode('v1', { content: 'local edit', properties: {} }, viewer1Source);
      await settle();

      const notifications = conflictNotifications.notifications.filter((n) => n.nodeId === 'v1');
      expect(notifications).toHaveLength(1);
      expect(notifications[0].conflictType).toBe('version-mismatch');
      expect(store.getNode('v1')).toMatchObject({ content: 'server edit', version: 2 });
    });

    it('raises one version-mismatch notification when a conversion conflicts, and the server node replaces it', async () => {
      const server = buildNode({ id: 'v2', content: 'server text', version: 5 });
      store.setNode(buildNode({ id: 'v2', content: '', version: 4 }), seedSource);
      updateSpy.mockRejectedValueOnce(versionConflict(server));

      store.updateNode(
        'v2',
        { content: '## ', nodeType: 'header', properties: { headerLevel: 2 } },
        viewer1Source
      );
      await settle();

      const notifications = conflictNotifications.notifications.filter((n) => n.nodeId === 'v2');
      expect(notifications).toHaveLength(1);
      expect(notifications[0].conflictType).toBe('version-mismatch');
      expect(store.getNode('v2')).toMatchObject({
        nodeType: 'text',
        content: 'server text',
        version: 5
      });
    });
  });
});
