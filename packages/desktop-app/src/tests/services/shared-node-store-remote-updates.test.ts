/**
 * Remote updates and the confirmed/pending model of SharedNodeStore ([The node store keeps
 * confirmed and pending state apart](nodespace://fe3566ae-281c-494c-b5bd-ae77dc03c6e1)).
 *
 * A node the daemon sends is confirmed state: it applies unless its version is lower than the
 * confirmed one, whether or not the node is focused, has an unsaved draft or has a write in
 * flight. A pending patch keeps showing over the confirmed value for the fields it sets, a
 * conflicting field is raised as a conflict, and the edit session decides what happens to the
 * text being typed.
 */

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { SharedNodeStore } from '../../lib/services/shared-node-store.svelte';
import { focusManager } from '../../lib/services/focus-manager.svelte';
import { conflictNotifications } from '../../lib/stores/conflict-notifications.svelte';
import { backendAdapter } from '../../lib/services/backend-adapter';
import type { Node } from '../../lib/types';
import type { UpdateSource } from '../../lib/types/update-protocol';
import { buildNode } from '../helpers/builders';

describe('SharedNodeStore — remote updates and pending edits', () => {
  let store: SharedNodeStore;

  const viewerSource: UpdateSource = { type: 'viewer', viewerId: 'viewer-1' };
  const databaseSource: UpdateSource = { type: 'database', reason: 'domain-event' };
  const surface = { applySessionPlacement: () => {}, showDraft: vi.fn() };

  /** Open an edit session on `id` and type into it, so its draft differs from its base. */
  const editWithDraft = (id: string): void => {
    focusManager.focusNode(id, 'default');
    const base = store.getNode(id)?.content ?? '';
    focusManager.attachSurface(id, 'default', surface, base);
    focusManager.recordEdit(surface, `${base} typed`, { start: 0, end: 0, direction: 'none' });
  };

  const versionMismatches = () =>
    conflictNotifications.notifications.filter((n) => n.conflictType === 'version-mismatch');

  beforeEach(() => {
    SharedNodeStore.resetInstance();
    store = SharedNodeStore.getInstance();
    focusManager.clearEditing();
    conflictNotifications.dismissAll();
    surface.showDraft.mockClear();
  });

  afterEach(() => {
    store.clearAll();
    focusManager.clearEditing();
    SharedNodeStore.resetInstance();
    vi.restoreAllMocks();
  });

  describe('a node updated remotely while focused', () => {
    it('is current after blur with no further write', () => {
      store.setNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      editWithDraft('n1');

      store.setNode(
        buildNode({
          id: 'n1',
          content: 'changed elsewhere',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 2
        }),
        databaseSource
      );
      focusManager.clearEditing(); // blur

      expect(store.getNode('n1')?.content).toBe('changed elsewhere');
      expect(store.getVersion('n1')).toBe(2);
    });

    it('is taken by the session while its draft equals its base', () => {
      store.setNode(
        buildNode({
          id: 'n2',
          content: 'hello',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      focusManager.focusNode('n2', 'default');
      focusManager.attachSurface('n2', 'default', surface, 'hello');

      store.setNode(
        buildNode({
          id: 'n2',
          content: 'remote text',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 2
        }),
        databaseSource
      );

      expect(store.getNode('n2')?.content).toBe('remote text');
      expect(focusManager.session?.draft).toBe('remote text');
      expect(surface.showDraft).toHaveBeenCalled();
    });

    it('leaves the draft of a session with unsaved text to the session', () => {
      store.setNode(
        buildNode({
          id: 'n3',
          content: 'hello',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      editWithDraft('n3');

      store.setNode(
        buildNode({
          id: 'n3',
          content: 'remote text',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 2
        }),
        databaseSource
      );

      expect(focusManager.session?.draft).toBe('hello typed');
      expect(surface.showDraft).not.toHaveBeenCalled();
    });
  });

  describe('a node with a pending edit', () => {
    it('applies the remote update to confirmed state and keeps showing the pending field', () => {
      store.setNode(
        buildNode({
          id: 'p1',
          content: 'initial',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      store.updateNode('p1', { content: 'user-typing-this' }, viewerSource);

      store.setNode(
        buildNode({
          id: 'p1',
          content: 'remote text',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 2
        }),
        databaseSource
      );

      expect(store.getNode('p1')?.content).toBe('user-typing-this');
      expect(store.getVersion('p1')).toBe(2);
    });

    it('raises one version-mismatch conflict for a field the patch and the remote update both changed', () => {
      store.setNode(
        buildNode({
          id: 'p2',
          content: 'initial',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      store.updateNode('p2', { content: 'mine' }, viewerSource);

      store.setNode(
        buildNode({
          id: 'p2',
          content: 'theirs',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 2
        }),
        databaseSource
      );
      store.setNode(
        buildNode({
          id: 'p2',
          content: 'theirs again',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 3
        }),
        databaseSource
      );

      expect(versionMismatches()).toHaveLength(1);
      expect(versionMismatches()[0].nodeId).toBe('p2');
    });

    it('shows a remote change to a field the patch does not set, with no conflict', () => {
      store.setNode(
        {
          ...buildNode({
            id: 'p3',
            content: 'initial',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString()
          }),
          properties: { a: 1, b: 1 }
        },
        databaseSource
      );
      store.updateNode('p3', { properties: { a: 2 } }, viewerSource);

      store.setNode(
        {
          ...buildNode({
            id: 'p3',
            content: 'initial',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString(),
            version: 2
          }),
          properties: { a: 1, b: 9 }
        },
        databaseSource
      );

      expect(store.getNode('p3')?.properties).toEqual({ a: 2, b: 9 });
      expect(versionMismatches()).toHaveLength(0);
    });

    it('shows the remote value once the pending write fails and its patch is dropped', async () => {
      store.setNode(
        buildNode({
          id: 'p4',
          content: 'initial',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      store.setNode(
        buildNode({
          id: 'p4',
          content: 'initial',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      vi.spyOn(backendAdapter, 'updateNode').mockRejectedValueOnce(new Error('offline'));

      store.updateNode('p4', { content: 'mine' }, viewerSource);
      store.setNode(
        buildNode({
          id: 'p4',
          content: 'theirs',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 2
        }),
        databaseSource
      );
      expect(store.getNode('p4')?.content).toBe('mine');

      await vi.waitFor(() => expect(store.getNode('p4')?.content).toBe('theirs'));
    });

    it('drops an older snapshot and never lowers the confirmed version', () => {
      store.setNode(
        buildNode({
          id: 'p5',
          content: 'newer',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 3
        }),
        databaseSource
      );

      const applied = store.setNode(
        buildNode({
          id: 'p5',
          content: 'older',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 2
        }),
        databaseSource
      );

      expect(applied).toBe(false);
      expect(store.getNode('p5')?.content).toBe('newer');
      expect(store.getVersion('p5')).toBe(3);
    });
  });

  describe('batchSetNodes', () => {
    it('applies every node of a database batch, focused or pending or not', () => {
      store.setNode(
        buildNode({
          id: 'b1',
          content: 'one',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      store.setNode(
        buildNode({
          id: 'b2',
          content: 'two',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      editWithDraft('b1');
      store.updateNode('b2', { content: 'typing' }, viewerSource);

      store.batchSetNodes(
        [
          buildNode({
            id: 'b1',
            content: 'one remote',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString(),
            version: 2
          }),
          buildNode({
            id: 'b2',
            content: 'two remote',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString(),
            version: 2
          }),
          buildNode({
            id: 'b3',
            content: 'new',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString()
          })
        ],
        databaseSource
      );

      expect(store.getNode('b1')?.content).toBe('one remote');
      expect(store.getNode('b2')?.content).toBe('typing');
      expect(store.getVersion('b2')).toBe(2);
      expect(store.getNode('b3')?.content).toBe('new');
    });
  });

  describe('a version conflict', () => {
    const conflict = (currentNode: Node | null) => ({
      message: 'Version conflict',
      code: 'VERSION_CONFLICT' as const,
      details: 'Aborted',
      conflictData: {
        node_id: currentNode?.id ?? 'unknown',
        expected: 1,
        actual: 2,
        current_node: currentNode
      }
    });

    const seedPersisted = (id: string, content: string, version = 1): void => {
      store.setNode(
        buildNode({
          id,
          content,
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version
        }),
        databaseSource
      );
      store.setNode(
        buildNode({
          id,
          content,
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version
        }),
        databaseSource
      );
    };

    it("takes the daemon's current node into confirmed state and drops the failed write's patch", async () => {
      seedPersisted('occ-1', 'server-old', 1);
      editWithDraft('occ-1');
      vi.spyOn(backendAdapter, 'updateNode').mockRejectedValueOnce(
        conflict(
          buildNode({
            id: 'occ-1',
            content: 'daemon-content',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString(),
            version: 2
          })
        )
      );

      store.updateNode('occ-1', { content: 'user is typing this' }, viewerSource);
      expect(store.getNode('occ-1')?.content).toBe('user is typing this');

      await vi.waitFor(() => expect(store.getNode('occ-1')?.content).toBe('daemon-content'));
      expect(store.getVersion('occ-1')).toBe(2);
      expect(store.isNodePersisted('occ-1')).toBe(true);
      expect(versionMismatches()).toHaveLength(1);
    });

    it('falls back to fetching the node when the conflict does not embed it', async () => {
      seedPersisted('occ-2', 'server-old', 1);
      vi.spyOn(backendAdapter, 'updateNode').mockRejectedValueOnce(conflict(null));
      vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(
        buildNode({
          id: 'occ-2',
          content: 'fetched',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 5
        })
      );

      store.updateNode('occ-2', { content: 'mine' }, viewerSource);

      await vi.waitFor(() => expect(store.getNode('occ-2')?.content).toBe('fetched'));
      expect(store.getVersion('occ-2')).toBe(5);
    });
  });

  describe('resyncNodeFromServer', () => {
    it('applies the fetched node to confirmed state whether or not the node is being edited', async () => {
      store.setNode(
        buildNode({
          id: 'r1',
          content: 'local',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        }),
        databaseSource
      );
      editWithDraft('r1');
      vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(
        buildNode({
          id: 'r1',
          content: 'server',
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString(),
          version: 4
        })
      );

      await store.resyncNodeFromServer('r1');

      expect(store.getNode('r1')?.content).toBe('server');
      expect(store.getVersion('r1')).toBe(4);
    });
  });
});
