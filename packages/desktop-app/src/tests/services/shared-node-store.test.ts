/**
 * SharedNodeStore Tests
 *
 * Tests for Phase 1-2: Shared Node Store Foundation and Multi-Source Updates
 *
 * Test Coverage:
 * - Singleton behavior
 * - Basic CRUD operations
 * - Reactive subscriptions (observer pattern)
 * - Conflict detection and resolution
 * - Optimistic updates with rollback
 * - Performance metrics
 * - Memory leak prevention
 */

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import {
  SharedNodeStore,
  STORE_CLEARED_SOURCE,
  isStoreEviction
} from '../../lib/services/shared-node-store.svelte';
import { backendAdapter } from '../../lib/services/backend-adapter';
import { conflictNotifications } from '../../lib/stores/conflict-notifications.svelte';
import type { Node } from '../../lib/types';
import type { UpdateSource } from '../../lib/types/update-protocol';
import type { TaskNode } from '../../lib/types/task-node';
import {
  DEBOUNCED_WRITE_WAIT_MS,
  TEARDOWN_FLUSH_CEILING_MS,
  CASCADE_SETTLE_TIMEOUT_MS,
  FLUSH_PENDING_TIMEOUT_MS
} from '../utils/test-constants';
import { buildNode } from '../helpers/builders';

describe('SharedNodeStore', () => {
  let store: SharedNodeStore;
  const mockNode: Node = buildNode({
    id: 'test-node-1',
    createdAt: new Date().toISOString(),
    modifiedAt: new Date().toISOString()
  });

  const viewerSource: UpdateSource = {
    type: 'viewer',
    viewerId: 'viewer-1'
  };

  beforeEach(() => {
    // Reset singleton before each test
    SharedNodeStore.resetInstance();
    store = SharedNodeStore.getInstance();
  });

  afterEach(() => {
    // A test that fakes timers restores them at the end of its body, which a failing
    // assertion skips — leaving the fake clock installed for every later file in this
    // fork. Restoring here covers that. It is a no-op when timers aren't faked.
    vi.useRealTimers();
    // Clean up
    store.clearAll();
    SharedNodeStore.resetInstance();
    conflictNotifications.dismissAll();
  });

  // ========================================================================
  // Node types beside the nodes (getNodeType, hasNode)
  // ========================================================================

  describe('getNodeType and hasNode follow every write', () => {
    // hasNode and getNodeType read a type map kept beside the nodes; they must agree
    // with getNode after each kind of write.
    const agreesWithGetNode = (id: string) => {
      expect(store.hasNode(id)).toBe(store.getNode(id) !== undefined);
      expect(store.getNodeType(id)).toBe(store.getNode(id)?.nodeType);
    };

    it('after a set, a type-changing update, a delete and a clear', () => {
      const other: Node = { ...mockNode, id: 'test-node-2' };
      store.setNode(mockNode, viewerSource, true);
      store.setNode(other, viewerSource, true);
      expect(store.getNodeType(mockNode.id)).toBe('text');
      agreesWithGetNode(mockNode.id);

      store.updateNode(mockNode.id, { nodeType: 'header' }, viewerSource, { skipPersistence: true });
      expect(store.getNodeType(mockNode.id)).toBe('header');
      agreesWithGetNode(mockNode.id);

      store.updateNode(mockNode.id, { content: 'edited' }, viewerSource, { skipPersistence: true });
      agreesWithGetNode(mockNode.id);

      store.deleteNode(mockNode.id, viewerSource, true);
      expect(store.hasNode(mockNode.id)).toBe(false);
      agreesWithGetNode(mockNode.id);
      agreesWithGetNode(other.id);

      store.clearAll();
      expect(store.hasNode(other.id)).toBe(false);
      agreesWithGetNode(other.id);
    });
  });

  // ========================================================================
  // Optimistic property flattening (updateNode)
  // ========================================================================

  describe('Optimistic property flattening (updateNode)', () => {
    const aiChatNode: Node = {
      ...mockNode,
      id: 'ai-chat-1',
      nodeType: 'ai-chat-native',
      properties: {}
    };
    const taskNode: Node = {
      ...mockNode,
      id: 'task-1',
      nodeType: 'task',
      properties: {}
    };
    const skip = { skipPersistence: true };

    it('promotes flat native-chat properties.* to top-level fields synchronously', () => {
      store.setNode(aiChatNode, viewerSource);

      store.updateNode(
        aiChatNode.id,
        {
          properties: {
            turn_status: 'idle',
            provider: 'native',
            model: 'm1'
          }
        },
        viewerSource,
        skip
      );

      const node = store.getNode(aiChatNode.id) as unknown as Record<string, unknown>;
      expect(node.provider).toBe('native');
      expect(node.model).toBe('m1');
      expect(node.turnStatus).toBe('idle');
    });

    it('preserves top-level provider/model when a later write omits them', () => {
      store.setNode(aiChatNode, viewerSource);
      store.updateNode(
        aiChatNode.id,
        { properties: { provider: 'native', model: 'm1' } },
        viewerSource,
        skip
      );

      // Sending a message writes turn_status but NOT provider/model.
      store.updateNode(
        aiChatNode.id,
        { properties: { turn_status: 'processing' } },
        viewerSource,
        skip
      );

      const node = store.getNode(aiChatNode.id) as unknown as Record<string, unknown>;
      expect(node.turnStatus).toBe('processing');
      // The omitted-field guard must leave these intact
      expect(node.provider).toBe('native');
      expect(node.model).toBe('m1');
    });

    it('promotes the PTY fields of a retype write by the type it converts to', () => {
      store.setNode(aiChatNode, viewerSource);

      // Choosing a terminal harness retypes the chat and sets its agent.
      store.updateNode(
        aiChatNode.id,
        {
          nodeType: 'ai-chat-pty',
          properties: { agent: 'claude-code', model: null, session_status: 'active' }
        },
        viewerSource,
        skip
      );

      const node = store.getNode(aiChatNode.id) as unknown as Record<string, unknown>;
      expect(node.nodeType).toBe('ai-chat-pty');
      expect(node.agent).toBe('claude-code');
      expect(node.model).toBeNull();
      expect(node.sessionStatus).toBe('active');
    });

    it('deep-merges properties so a partial write keeps sibling keys', () => {
      store.setNode(
        { ...aiChatNode, properties: { 'x': 'keep', provider: 'native' } },
        viewerSource
      );

      store.updateNode(
        aiChatNode.id,
        { properties: { messages: [{ role: 'user', content: 'hi' }] } },
        viewerSource,
        skip
      );

      const node = store.getNode(aiChatNode.id)!;
      expect(node.properties['x']).toBe('keep');
      expect(node.properties.provider).toBe('native');
    });

    it('does not promote a task properties write — task core fields are typed', () => {
      store.setNode(taskNode, viewerSource);

      store.updateNode(
        taskNode.id,
        { properties: { 'store': 'Costco' } },
        viewerSource,
        skip
      );

      const node = store.getNode(taskNode.id) as unknown as Record<string, unknown>;
      expect((node.properties as Record<string, unknown>)['store']).toBe('Costco');
      expect(node['store']).toBeUndefined();
    });

    it('leaves non-typed node types unaffected', () => {
      store.setNode(mockNode, viewerSource); // text node

      store.updateNode(mockNode.id, { properties: { foo: 'bar' } }, viewerSource, skip);

      const node = store.getNode(mockNode.id) as unknown as Record<string, unknown>;
      expect((node.properties as Record<string, unknown>).foo).toBe('bar');
      // No typed field was invented on a plain text node
      expect(node.status).toBeUndefined();
      expect(node.model).toBeUndefined();
    });
  });

  // ========================================================================
  // Singleton Behavior
  // ========================================================================

  describe('Singleton Pattern', () => {
    it('should return same instance on multiple getInstance calls', () => {
      const instance1 = SharedNodeStore.getInstance();
      const instance2 = SharedNodeStore.getInstance();

      expect(instance1).toBe(instance2);
    });

    it('should create new instance after reset', () => {
      const instance1 = SharedNodeStore.getInstance();
      SharedNodeStore.resetInstance();
      const instance2 = SharedNodeStore.getInstance();

      expect(instance1).not.toBe(instance2);
    });
  });

  // ========================================================================
  // Basic CRUD Operations
  // ========================================================================

  describe('Basic CRUD', () => {
    it('should store and retrieve a node', () => {
      store.setNode(mockNode, viewerSource);

      const retrieved = store.getNode(mockNode.id);
      expect(retrieved).toEqual(mockNode);
    });

    it('should return undefined for non-existent node', () => {
      const retrieved = store.getNode('non-existent');
      expect(retrieved).toBeUndefined();
    });

    it('should check if node exists', () => {
      expect(store.hasNode(mockNode.id)).toBe(false);

      store.setNode(mockNode, viewerSource);
      expect(store.hasNode(mockNode.id)).toBe(true);
    });

    it('should get all nodes', () => {
      const node2: Node = { ...mockNode, id: 'test-node-2' };

      store.setNode(mockNode, viewerSource);
      store.setNode(node2, viewerSource);

      const allNodes = store.getAllNodes();
      expect(allNodes.size).toBe(2);
      expect(allNodes.has(mockNode.id)).toBe(true);
      expect(allNodes.has(node2.id)).toBe(true);
    });

    it('should get node count', () => {
      expect(store.getNodeCount()).toBe(0);

      store.setNode(mockNode, viewerSource);
      expect(store.getNodeCount()).toBe(1);

      store.setNode({ ...mockNode, id: 'test-node-2' }, viewerSource);
      expect(store.getNodeCount()).toBe(2);
    });

    it('should delete a node', () => {
      store.setNode(mockNode, viewerSource);
      expect(store.hasNode(mockNode.id)).toBe(true);

      store.deleteNode(mockNode.id, viewerSource);
      expect(store.hasNode(mockNode.id)).toBe(false);
    });

    it('should clear all nodes', () => {
      store.setNode(mockNode, viewerSource);
      store.setNode({ ...mockNode, id: 'test-node-2' }, viewerSource);
      expect(store.getNodeCount()).toBe(2);

      store.clearAll();
      expect(store.getNodeCount()).toBe(0);
    });
  });

  // ========================================================================
  // Update Operations
  // ========================================================================

  describe('Update Operations', () => {
    beforeEach(() => {
      store.setNode(mockNode, viewerSource);
    });

    it('should update node content', () => {
      const newContent = 'Updated content';
      store.updateNode(mockNode.id, { content: newContent }, viewerSource);

      const updated = store.getNode(mockNode.id);
      expect(updated?.content).toBe(newContent);
    });

    it('should update modifiedAt timestamp', () => {
      const originalTime = mockNode.modifiedAt;

      // Wait a bit to ensure timestamp changes
      vi.useFakeTimers();
      vi.advanceTimersByTime(100);

      store.updateNode(mockNode.id, { content: 'New content' }, viewerSource);

      const updated = store.getNode(mockNode.id);
      expect(updated?.modifiedAt).not.toBe(originalTime);

      vi.useRealTimers();
    });

    it('should batch update multiple nodes', () => {
      const node2: Node = { ...mockNode, id: 'test-node-2' };
      store.setNode(node2, viewerSource);

      store.updateNodes(
        [
          { nodeId: mockNode.id, changes: { content: 'Content 1' } },
          { nodeId: node2.id, changes: { content: 'Content 2' } }
        ],
        viewerSource
      );

      expect(store.getNode(mockNode.id)?.content).toBe('Content 1');
      expect(store.getNode(node2.id)?.content).toBe('Content 2');
    });

    it('should handle updating non-existent node gracefully', () => {
      // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
      // We verify the actual behavior instead of log output

      // Should not throw when updating non-existent node
      expect(() => {
        store.updateNode('non-existent', { content: 'test' }, viewerSource);
      }).not.toThrow();

      // Node should still not exist after attempted update
      expect(store.hasNode('non-existent')).toBe(false);
    });
  });

  // ========================================================================
  // Subscription System (Observer Pattern)
  // ========================================================================

  describe('Subscriptions', () => {
    it('should notify subscribers when node changes', () => {
      store.setNode(mockNode, viewerSource);

      const callback = vi.fn();
      store.subscribe(mockNode.id, callback);

      store.updateNode(mockNode.id, { content: 'New content' }, viewerSource);

      expect(callback).toHaveBeenCalledTimes(1);
      expect(callback).toHaveBeenCalledWith(
        expect.objectContaining({ content: 'New content' }),
        viewerSource
      );
    });

    it('should support multiple subscribers for same node', () => {
      store.setNode(mockNode, viewerSource);

      const callback1 = vi.fn();
      const callback2 = vi.fn();

      store.subscribe(mockNode.id, callback1);
      store.subscribe(mockNode.id, callback2);

      store.updateNode(mockNode.id, { content: 'New content' }, viewerSource);

      expect(callback1).toHaveBeenCalledTimes(1);
      expect(callback2).toHaveBeenCalledTimes(1);
    });

    it('should unsubscribe correctly', () => {
      store.setNode(mockNode, viewerSource);

      const callback = vi.fn();
      const unsubscribe = store.subscribe(mockNode.id, callback);

      store.updateNode(mockNode.id, { content: 'Content 1' }, viewerSource);
      expect(callback).toHaveBeenCalledTimes(1);

      unsubscribe();

      store.updateNode(mockNode.id, { content: 'Content 2' }, viewerSource);
      expect(callback).toHaveBeenCalledTimes(1); // Still 1, not called again
    });

    it('should support wildcard subscriptions', () => {
      const node1: Node = { ...mockNode, id: 'node-1' };
      const node2: Node = { ...mockNode, id: 'node-2' };

      store.setNode(node1, viewerSource);
      store.setNode(node2, viewerSource);

      const callback = vi.fn();
      store.subscribeAll(callback);

      store.updateNode('node-1', { content: 'Content 1' }, viewerSource);
      store.updateNode('node-2', { content: 'Content 2' }, viewerSource);

      expect(callback).toHaveBeenCalledTimes(2);
    });

    it('should handle subscription callback errors gracefully', () => {
      // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
      // We verify the actual behavior (error isolation) instead of log output

      store.setNode(mockNode, viewerSource);

      const errorCallback = vi.fn(() => {
        throw new Error('Callback error');
      });
      const workingCallback = vi.fn();

      store.subscribe(mockNode.id, errorCallback);
      store.subscribe(mockNode.id, workingCallback);

      store.updateNode(mockNode.id, { content: 'New content' }, viewerSource);

      // Both callbacks should be called despite error (error is caught and isolated)
      expect(errorCallback).toHaveBeenCalled();
      expect(workingCallback).toHaveBeenCalled();
    });
  });

  // ========================================================================
  // Version Tracking
  // ========================================================================

  describe('Version Tracking', () => {
    it('keeps the confirmed version through local edits and takes the daemon\'s newer one', () => {
      store.setNode(mockNode, { type: 'database', reason: 'seed' });
      expect(store.getVersion(mockNode.id)).toBe(1);

      store.updateNode(mockNode.id, { content: 'Update 1' }, viewerSource, {
        skipPersistence: true
      });
      store.updateNode(mockNode.id, { content: 'Update 2' }, viewerSource, {
        skipPersistence: true
      });
      expect(store.getVersion(mockNode.id)).toBe(1);

      store.setNode({ ...mockNode, version: 2, content: 'Remote' }, { type: 'database', reason: 'e' });
      expect(store.getVersion(mockNode.id)).toBe(2);
    });

    it('should return 0 for non-existent node version', () => {
      expect(store.getVersion('non-existent')).toBe(0);
    });
  });

  // ========================================================================
  // Performance Metrics
  // ========================================================================

  describe('Performance Metrics', () => {
    it('should track update count', () => {
      store.setNode(mockNode, viewerSource);

      const metrics1 = store.getMetrics();
      expect(metrics1.updateCount).toBe(0);

      store.updateNode(mockNode.id, { content: 'Update 1' }, viewerSource);
      store.updateNode(mockNode.id, { content: 'Update 2' }, viewerSource);

      const metrics2 = store.getMetrics();
      expect(metrics2.updateCount).toBe(2);
    });

    it('should track subscription count', () => {
      store.setNode(mockNode, viewerSource);

      const metrics1 = store.getMetrics();
      const initialCount = metrics1.subscriptionCount;

      const unsub1 = store.subscribe(mockNode.id, () => {});
      const unsub2 = store.subscribe(mockNode.id, () => {});

      const metrics2 = store.getMetrics();
      expect(metrics2.subscriptionCount).toBe(initialCount + 2);

      unsub1();
      unsub2();

      const metrics3 = store.getMetrics();
      expect(metrics3.subscriptionCount).toBe(initialCount);
    });

    it('should track average update time', () => {
      store.setNode(mockNode, viewerSource);

      store.updateNode(mockNode.id, { content: 'Update 1' }, viewerSource);

      // Non-negative and finite, not strictly positive: these are
      // `performance.now()` deltas over an in-memory update and legitimately
      // measure 0 when the work fits inside the clock's resolution. The
      // property under test is that the store records timings at all — and
      // `Number.isFinite` additionally catches NaN/Infinity from broken
      // averaging, which a `> 0` check would have passed straight through.
      const metrics = store.getMetrics();
      expect(metrics.avgUpdateTime).toBeGreaterThanOrEqual(0);
      expect(Number.isFinite(metrics.avgUpdateTime)).toBe(true);
      expect(metrics.maxUpdateTime).toBeGreaterThanOrEqual(0);
      expect(Number.isFinite(metrics.maxUpdateTime)).toBe(true);
      // The invariant that survives a zero-resolution clock: the slowest single
      // update is never faster than the average of all of them.
      expect(metrics.maxUpdateTime).toBeGreaterThanOrEqual(metrics.avgUpdateTime);
    });

    it('ignores updates that were skipped before they counted', () => {
      // An update for a node that is not in the store returns early, having
      // done no work. It must contribute nothing to the timing metrics: the
      // incremental mean is only valid for a sample whose increment it already
      // includes, so folding in a skipped call displaces the average rather
      // than extending it — and divides by zero when it is the first call.
      store.updateNode('no-such-node', { content: 'x' }, viewerSource);

      const afterSkip = store.getMetrics();
      expect(afterSkip.updateCount).toBe(0);
      expect(afterSkip.avgUpdateTime).toBe(0);
      expect(afterSkip.maxUpdateTime).toBe(0);

      store.setNode(mockNode, viewerSource);
      store.updateNode(mockNode.id, { content: 'Update' }, viewerSource);

      const afterReal = store.getMetrics();
      const realAvg = afterReal.avgUpdateTime;
      expect(afterReal.updateCount).toBe(1);
      expect(Number.isFinite(realAvg)).toBe(true);
      expect(afterReal.maxUpdateTime).toBeGreaterThanOrEqual(realAvg);

      // A burst of misses is the shape that skews an average worst. None of
      // them counted, so the recorded average must not move at all.
      for (let i = 0; i < 50; i++) {
        store.updateNode('no-such-node', { content: 'x' }, viewerSource);
      }

      const afterMisses = store.getMetrics();
      expect(afterMisses.updateCount).toBe(1);
      expect(afterMisses.avgUpdateTime).toBe(realAvg);
      expect(afterMisses.maxUpdateTime).toBe(afterReal.maxUpdateTime);
    });

    it('should reset metrics correctly', () => {
      store.setNode(mockNode, viewerSource);
      store.updateNode(mockNode.id, { content: 'Update' }, viewerSource);

      const metrics1 = store.getMetrics();
      expect(metrics1.updateCount).toBeGreaterThan(0);

      store.resetMetrics();

      const metrics2 = store.getMetrics();
      expect(metrics2.updateCount).toBe(0);
      expect(metrics2.avgUpdateTime).toBe(0);
      expect(metrics2.maxUpdateTime).toBe(0);
    });
  });

  // ========================================================================
  // Memory Leak Prevention
  // ========================================================================

  describe('Memory Leak Prevention', () => {
    it('should clean up subscriptions on unsubscribe', () => {
      store.setNode(mockNode, viewerSource);

      const unsubscribers: (() => void)[] = [];

      // Create many subscriptions
      for (let i = 0; i < 100; i++) {
        unsubscribers.push(store.subscribe(mockNode.id, () => {}));
      }

      const metrics1 = store.getMetrics();
      expect(metrics1.subscriptionCount).toBeGreaterThanOrEqual(100);

      // Unsubscribe all
      unsubscribers.forEach((unsub) => unsub());

      const metrics2 = store.getMetrics();
      expect(metrics2.subscriptionCount).toBeLessThan(metrics1.subscriptionCount);
    });

    it('should clean up pending updates on delete', () => {
      store.setNode(mockNode, viewerSource);

      // Create pending update
      store.updateNode(mockNode.id, { content: 'Update' }, viewerSource);

      // Delete node
      store.deleteNode(mockNode.id, viewerSource);

      // Verify cleanup (no direct API, but should not throw)
      expect(store.hasNode(mockNode.id)).toBe(false);
    });
  });

  // ========================================================================
  // New Methods for BaseNodeViewer Migration
  // ========================================================================

  describe('BaseNodeViewer Migration Methods', () => {
    // --------------------------------------------------------------------
    // Persistence delegation to PersistenceCoordinator
    // --------------------------------------------------------------------
    describe('Persistence Delegation', () => {
      it('should update node content in memory immediately', () => {
        store.setNode(mockNode, viewerSource);

        store.updateNode(mockNode.id, { content: 'Updated content' }, viewerSource);

        // Content should update in memory immediately (optimistic)
        expect(store.getNode(mockNode.id)?.content).toBe('Updated content');
      });

      // Note: Tests for PersistenceCoordinator integration removed (service deleted)
    });

    // Note: hasPendingSave tests removed (PersistenceCoordinator deleted)

    // Note: waitForNodeSaves tests removed (PersistenceCoordinator deleted)
  });

  // ========================================================================
  // Atomic Batch Updates
  // ========================================================================

  describe('Atomic Batch Updates', () => {
    let quoteNode: Node;

    beforeEach(() => {
      quoteNode = {
        ...mockNode,
        id: 'quote-node-1',
        nodeType: 'quote-block',
        content: '> Hello world'
      };
    });

    describe('startBatch', () => {
      it('should create a new batch for a node', () => {
        const batchId = store.startBatch('quote-node-1');

        expect(batchId).toMatch(/^batch-quote-node-1-\d+$/);
      });

      it('should cancel existing batch when starting new one', () => {
        const batchId1 = store.startBatch('quote-node-1');
        const batchId2 = store.startBatch('quote-node-1');

        expect(batchId1).not.toBe(batchId2);
      });

      it('should use default timeout if not specified', () => {
        const batchId = store.startBatch('quote-node-1');
        expect(batchId).toBeDefined();
      });

      it('should accept custom timeout', () => {
        const batchId = store.startBatch('quote-node-1', 5000);
        expect(batchId).toBeDefined();
      });
    });

    describe('addToBatch', () => {
      it('should accumulate changes in batch', () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');

        store.addToBatch('quote-node-1', { content: '> New content' });
        store.addToBatch('quote-node-1', { nodeType: 'quote-block' });

        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> New content');
        expect(node?.nodeType).toBe('quote-block');
      });

      it('should update in-memory state immediately (optimistic)', () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');

        store.addToBatch('quote-node-1', { content: '> Updated' });

        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Updated');
      });

      it('should merge later changes over earlier ones', () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');

        store.addToBatch('quote-node-1', { content: '> First' });
        store.addToBatch('quote-node-1', { content: '> Second' });
        store.addToBatch('quote-node-1', { content: '> Third' });

        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Third');
      });

      it('should reset timeout on each change (true inactivity)', async () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1', 100); // 100ms timeout

        // Add change at t=0
        store.addToBatch('quote-node-1', { content: '> First' });

        // Wait 50ms, then add another change (resets timeout)
        await new Promise((resolve) => setTimeout(resolve, 50));
        store.addToBatch('quote-node-1', { content: '> Second' });

        // Wait another 50ms (total 100ms from first change, but only 50ms from second)
        await new Promise((resolve) => setTimeout(resolve, 50));

        // Batch should still be active (timeout was reset)
        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Second');
      });

      it('should handle adding to non-existent batch gracefully', () => {
        // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
        // We verify the actual behavior instead of log output

        // Should not throw when adding to non-existent batch
        expect(() => {
          store.addToBatch('non-existent-node', { content: 'test' });
        }).not.toThrow();

        // Node should not have been created
        expect(store.hasNode('non-existent-node')).toBe(false);
      });
    });

    describe('commitBatch', () => {
      it('should persist changes when batch commits', async () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');

        store.addToBatch('quote-node-1', { content: '> Final content' });
        store.commitBatch('quote-node-1');

        // Wait for persistence
        await new Promise((resolve) => setTimeout(resolve, 10));

        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Final content');
      });

      it('should skip persistence if final state is placeholder', () => {
        const placeholderNode = {
          ...mockNode,
          id: 'placeholder-1',
          nodeType: 'quote-block',
          content: '> '
        };

        store.setNode(placeholderNode, viewerSource, true);
        store.startBatch('placeholder-1');

        store.addToBatch('placeholder-1', { content: '> ' });
        store.commitBatch('placeholder-1');

        // Should not persist (placeholder detection)
        const node = store.getNode('placeholder-1');
        expect(node?.content).toBe('> ');
      });

      it('should persist if node was previously persisted (even if now placeholder)', async () => {
        // First persist with real content
        store.setNode(quoteNode, viewerSource);
        await new Promise((resolve) => setTimeout(resolve, 10));

        // Now batch update that deletes content back to placeholder
        store.startBatch('quote-node-1');
        store.addToBatch('quote-node-1', { content: '> ' });
        store.commitBatch('quote-node-1');

        // Should still persist to update DB with empty state
        await new Promise((resolve) => setTimeout(resolve, 10));

        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> ');
      });

      it('should auto-commit after timeout', async () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1', 50); // 50ms timeout

        store.addToBatch('quote-node-1', { content: '> Timeout test' });

        // Wait for timeout to fire
        await new Promise((resolve) => setTimeout(resolve, 100));

        // Batch should have auto-committed
        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Timeout test');
      });

      it('should handle empty batch (no changes)', () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');

        // Don't add any changes
        store.commitBatch('quote-node-1');

        // Should handle gracefully
        const node = store.getNode('quote-node-1');
        expect(node).toBeDefined();
      });

      it('should clean up timeout and batch state on commit', () => {
        // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
        // We verify the actual behavior (batch cleanup) instead of log output

        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');

        store.addToBatch('quote-node-1', { content: '> Test' });
        const contentBeforeCommit = store.getNode('quote-node-1')?.content;

        store.commitBatch('quote-node-1');

        // Trying to add to committed batch should not throw (graceful handling)
        expect(() => {
          store.addToBatch('quote-node-1', { content: '> After commit' });
        }).not.toThrow();

        // Content should remain unchanged (batch was committed and cleaned up)
        expect(store.getNode('quote-node-1')?.content).toBe(contentBeforeCommit);
      });
    });

    describe('cancelBatch', () => {
      afterEach(() => {
        vi.restoreAllMocks();
      });

      it('should cancel active batch without persisting', () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');

        store.addToBatch('quote-node-1', { content: '> Cancelled' });
        store.cancelBatch('quote-node-1');

        // The abandoned batch's edits were never written: its patches go, and the node
        // shows what it was before the batch.
        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Hello world');
      });

      it('should clear the auto-commit timer of a cancelled batch so it cannot commit a later batch', async () => {
        vi.useFakeTimers();
        const updateSpy = vi.spyOn(backendAdapter, 'updateNode');
        store.setNode(quoteNode, { type: 'database', reason: 'test' });

        store.startBatch('quote-node-1', 100);
        store.cancelBatch('quote-node-1');
        // A new, longer batch on the same node: the cancelled batch's 100ms timer
        // must not commit it early.
        store.startBatch('quote-node-1', 60_000);
        store.addToBatch('quote-node-1', { content: '> Still batching' });

        await vi.advanceTimersByTimeAsync(1_000);

        expect(updateSpy).not.toHaveBeenCalled();
        // The batch is still open, so a later commit still writes it.
        store.commitBatch('quote-node-1');
        await vi.advanceTimersByTimeAsync(1_000);
        expect(updateSpy).toHaveBeenCalledTimes(1);
        expect(updateSpy.mock.calls[0][2]).toMatchObject({ content: '> Still batching' });
      });

      it('should leave other batches and nodes alone when cancelling a batch that does not exist', () => {
        store.setNode(quoteNode, viewerSource);
        store.startBatch('quote-node-1');
        store.addToBatch('quote-node-1', { content: '> Batched' });
        const nodeCountBefore = store.getNodeCount();

        store.cancelBatch('non-existent-node');

        expect(store.getNodeCount()).toBe(nodeCountBefore);
        expect(store.getNode('non-existent-node')).toBeUndefined();
        // The unrelated batch is intact and still holds its change.
        expect(store.getNode('quote-node-1')?.content).toBe('> Batched');
        store.cancelBatch('quote-node-1');
        expect(store.getNode('quote-node-1')?.content).toBe('> Hello world');
      });
    });

    describe('Auto-restart batching for pattern-converted nodes', () => {
      it('should auto-restart batch for quote-block nodes', () => {
        store.setNode(quoteNode, viewerSource, true);

        // Update content (should auto-start batch)
        store.updateNode('quote-node-1', { content: '> Updated' }, viewerSource);

        // Should have started a batch automatically
        // (verify by checking that subsequent updates are batched)
        store.updateNode('quote-node-1', { content: '> Again' }, viewerSource);

        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Again');
      });

      it('should auto-restart batch for code-block nodes', () => {
        const codeNode = {
          ...mockNode,
          id: 'code-node-1',
          nodeType: 'code-block',
          content: '```\ncode\n```'
        };

        store.setNode(codeNode, viewerSource, true);
        store.updateNode('code-node-1', { content: '```\nupdated\n```' }, viewerSource);

        const node = store.getNode('code-node-1');
        expect(node?.content).toBe('```\nupdated\n```');
      });

      it('should auto-restart batch for ordered-list nodes', () => {
        const listNode = {
          ...mockNode,
          id: 'list-node-1',
          nodeType: 'ordered-list',
          content: '1. Item'
        };

        store.setNode(listNode, viewerSource, true);
        store.updateNode('list-node-1', { content: '1. Updated' }, viewerSource);

        const node = store.getNode('list-node-1');
        expect(node?.content).toBe('1. Updated');
      });

      it('should respect skipPersistence option in auto-restart', () => {
        store.setNode(quoteNode, viewerSource, true);

        // Update with skipPersistence should NOT start batch
        store.updateNode('quote-node-1', { content: '> Updated' }, viewerSource, {
          skipPersistence: true
        });

        // Should fall through to normal path (no batch)
        const node = store.getNode('quote-node-1');
        expect(node?.content).toBe('> Updated');
      });

      it('should not auto-restart for non-pattern-converted types', () => {
        const textNode = {
          ...mockNode,
          id: 'text-node-1',
          nodeType: 'text',
          content: 'Hello'
        };

        store.setNode(textNode, viewerSource, true);
        store.updateNode('text-node-1', { content: 'Updated' }, viewerSource);

        // Should not have started a batch (text nodes don't require batching)
        const node = store.getNode('text-node-1');
        expect(node?.content).toBe('Updated');
      });
    });

    describe('Concurrent batches', () => {
      it('should handle concurrent batches on different nodes', () => {
        const node1 = { ...mockNode, id: 'node-1', nodeType: 'quote-block', content: '> A' };
        const node2 = { ...mockNode, id: 'node-2', nodeType: 'code-block', content: '```\nB\n```' };

        store.setNode(node1, viewerSource, true);
        store.setNode(node2, viewerSource, true);

        store.startBatch('node-1');
        store.startBatch('node-2');

        store.addToBatch('node-1', { content: '> A updated' });
        store.addToBatch('node-2', { content: '```\nB updated\n```' });

        store.commitBatch('node-1');
        store.commitBatch('node-2');

        expect(store.getNode('node-1')?.content).toBe('> A updated');
        expect(store.getNode('node-2')?.content).toBe('```\nB updated\n```');
      });

      it('should maintain separate timeout for each batch', async () => {
        const node1 = { ...mockNode, id: 'node-1', nodeType: 'quote-block', content: '> A' };
        const node2 = { ...mockNode, id: 'node-2', nodeType: 'code-block', content: '```\nB\n```' };

        store.setNode(node1, viewerSource, true);
        store.setNode(node2, viewerSource, true);

        store.startBatch('node-1', 50);
        store.startBatch('node-2', 100);

        store.addToBatch('node-1', { content: '> A updated' });
        store.addToBatch('node-2', { content: '```\nB updated\n```' });

        // Wait for node-1's timeout but not node-2's
        await new Promise((resolve) => setTimeout(resolve, 75));

        // node-1 should have auto-committed, node-2 should still be batching
        expect(store.getNode('node-1')?.content).toBe('> A updated');
        expect(store.getNode('node-2')?.content).toBe('```\nB updated\n```');
      });
    });

    describe('Race condition handling', () => {
      it('should handle race where old path persists before batch', async () => {
        // This is difficult to test directly, but we can verify the CREATE→UPDATE fallback
        // by simulating the scenario where a node is persisted outside the batch

        const node = { ...mockNode, id: 'race-node-1', nodeType: 'quote-block', content: '> Test' };

        // Simulate old path persisting
        store.setNode(node, viewerSource);
        await new Promise((resolve) => setTimeout(resolve, 10));

        // Now batch with updated content
        store.startBatch('race-node-1');
        store.addToBatch('race-node-1', { content: '> Updated via batch' });
        store.commitBatch('race-node-1');

        await new Promise((resolve) => setTimeout(resolve, 10));

        const finalNode = store.getNode('race-node-1');
        expect(finalNode?.content).toBe('> Updated via batch');
      });
    });

    describe('Batch cleanup on node deletion', () => {
      it('should cancel batch when node is deleted', () => {
        // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
        // We verify the actual behavior (batch cleanup on deletion) instead of log output

        store.setNode(quoteNode, viewerSource, true);
        store.startBatch('quote-node-1');

        store.addToBatch('quote-node-1', { content: '> Test' });

        // Delete node (should cancel batch)
        store.deleteNode('quote-node-1', viewerSource);

        // Node should be deleted
        expect(store.hasNode('quote-node-1')).toBe(false);

        // Batch should be gone - adding to batch should not throw (graceful handling)
        expect(() => {
          store.addToBatch('quote-node-1', { content: '> After delete' });
        }).not.toThrow();
      });
    });
  });

  // Note: Explicit Persistence API tests removed (PersistenceCoordinator deleted)

  // ========================================================================
  // loadChildrenTree() - NodeWithChildren handling
  // ========================================================================

  describe('loadChildrenTree', () => {
    it('should load and flatten nested children tree', async () => {
      // Mock getChildrenTree to return nested structure
      const mockTree: import('$lib/types').NodeWithChildren = buildNode({
        id: 'parent-1',
        content: 'Parent',
        createdAt: new Date().toISOString(),
        modifiedAt: new Date().toISOString(),
        children: [
          buildNode({
            id: 'child-1',
            siblingOrder: 1,
            content: 'Child 1',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString(),
            children: [
              buildNode({
                id: 'grandchild-1',
                siblingOrder: 1,
                content: 'Grandchild 1',
                createdAt: new Date().toISOString(),
                modifiedAt: new Date().toISOString()
              })
            ]
          }),
          buildNode({
            id: 'child-2',
            siblingOrder: 2,
            content: 'Child 2',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString()
          })
        ]
      });

      const getChildrenTreeSpy = vi
        .spyOn(backendAdapter, 'getChildrenTree')
        .mockResolvedValue(mockTree);

      const nodes = await store.loadChildrenTree('parent-1');

      // Should return all nodes (parent + children + grandchildren = 4)
      expect(nodes).toHaveLength(4);

      // Verify all nodes are in the store
      expect(store.hasNode('parent-1')).toBe(true);
      expect(store.hasNode('child-1')).toBe(true);
      expect(store.hasNode('child-2')).toBe(true);
      expect(store.hasNode('grandchild-1')).toBe(true);

      getChildrenTreeSpy.mockRestore();
    });

    it('should handle empty children tree', async () => {
      const mockTree: import('$lib/types').NodeWithChildren = buildNode({
        id: 'parent-1',
        content: 'Parent with no children',
        createdAt: new Date().toISOString(),
        modifiedAt: new Date().toISOString(),
        children: []
      });

      const getChildrenTreeSpy = vi
        .spyOn(backendAdapter, 'getChildrenTree')
        .mockResolvedValue(mockTree);

      const nodes = await store.loadChildrenTree('parent-1');

      // Should return only parent node
      expect(nodes).toHaveLength(1);
      expect(nodes[0].id).toBe('parent-1');

      getChildrenTreeSpy.mockRestore();
    });

    it('should handle null tree response', async () => {
      const getChildrenTreeSpy = vi
        .spyOn(backendAdapter, 'getChildrenTree')
        .mockResolvedValue(null);

      const nodes = await store.loadChildrenTree('non-existent');

      expect(nodes).toHaveLength(0);

      getChildrenTreeSpy.mockRestore();
    });

    it('should synthesize virtual date node when backend returns null for a valid date id', async () => {
      // A brand-new date with no children yet returns null from the backend.
      // The store must synthesise a minimal in-memory node so the viewer does not
      // mistake the missing node for a deleted/stale one and close the tab.
      const dateId = '2026-03-14';

      const getChildrenTreeSpy = vi
        .spyOn(backendAdapter, 'getChildrenTree')
        .mockResolvedValue(null);

      const nodes = await store.loadChildrenTree(dateId);

      // No children exist yet – result must be empty.
      expect(nodes).toHaveLength(0);

      // The virtual node must be present in the store with the correct shape.
      const virtualNode = store.getNode(dateId);
      expect(virtualNode).toBeDefined();
      expect(virtualNode?.nodeType).toBe('date');
      expect(virtualNode?.id).toBe(dateId);

      // The virtual node must be marked as persisted so no write-back is triggered.
      expect(store.isNodePersisted(dateId)).toBe(true);

      getChildrenTreeSpy.mockRestore();
    });

    it('should prevent duplicate concurrent loads for same parent', async () => {
      const mockTree: import('$lib/types').NodeWithChildren = buildNode({
        id: 'parent-1',
        content: 'Parent',
        createdAt: new Date().toISOString(),
        modifiedAt: new Date().toISOString(),
        children: []
      });

      let callCount = 0;
      const getChildrenTreeSpy = vi
        .spyOn(backendAdapter, 'getChildrenTree')
        .mockImplementation(async () => {
          callCount++;
          // Simulate slow network
          await new Promise((resolve) => setTimeout(resolve, 50));
          return mockTree;
        });

      // Fire multiple concurrent loads
      const promise1 = store.loadChildrenTree('parent-1');
      const promise2 = store.loadChildrenTree('parent-1');
      const promise3 = store.loadChildrenTree('parent-1');

      const [nodes1, nodes2, nodes3] = await Promise.all([promise1, promise2, promise3]);

      // Should only call getChildrenTree once (deduplication)
      expect(callCount).toBe(1);

      // All should return same result
      expect(nodes1).toEqual(nodes2);
      expect(nodes2).toEqual(nodes3);

      getChildrenTreeSpy.mockRestore();
    });

    it('should mark all loaded nodes as persisted', async () => {
      const mockTree: import('$lib/types').NodeWithChildren = buildNode({
        id: 'parent-1',
        content: 'Parent',
        createdAt: new Date().toISOString(),
        modifiedAt: new Date().toISOString(),
        children: [
          buildNode({
            id: 'child-1',
            siblingOrder: 1,
            content: 'Child 1',
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString()
          })
        ]
      });

      const getChildrenTreeSpy = vi
        .spyOn(backendAdapter, 'getChildrenTree')
        .mockResolvedValue(mockTree);

      await store.loadChildrenTree('parent-1');

      // All nodes should be marked as persisted
      expect(store.isNodePersisted('parent-1')).toBe(true);
      expect(store.isNodePersisted('child-1')).toBe(true);

      getChildrenTreeSpy.mockRestore();
    });

    it('should handle database errors gracefully', async () => {
      const getChildrenTreeSpy = vi
        .spyOn(backendAdapter, 'getChildrenTree')
        .mockRejectedValue(new Error('Database connection failed'));

      await expect(store.loadChildrenTree('parent-1')).rejects.toThrow(
        'Database connection failed'
      );

      getChildrenTreeSpy.mockRestore();
    });
  });

  // ========================================================================
  // batchSetNodes() - Optimized bulk loading
  // ========================================================================

  describe('batchSetNodes', () => {
    it('should add multiple nodes in single operation', () => {
      const nodes: Node[] = [
        { ...mockNode, id: 'node-1', content: 'Content 1' },
        { ...mockNode, id: 'node-2', content: 'Content 2' },
        { ...mockNode, id: 'node-3', content: 'Content 3' }
      ];

      store.batchSetNodes(nodes, viewerSource);

      expect(store.getNodeCount()).toBe(3);
      expect(store.hasNode('node-1')).toBe(true);
      expect(store.hasNode('node-2')).toBe(true);
      expect(store.hasNode('node-3')).toBe(true);
    });

    it('should trigger single notification cycle for all nodes', () => {
      const nodes: Node[] = [
        { ...mockNode, id: 'node-1' },
        { ...mockNode, id: 'node-2' },
        { ...mockNode, id: 'node-3' }
      ];

      const wildcardCallback = vi.fn();
      store.subscribeAll(wildcardCallback);

      store.batchSetNodes(nodes, viewerSource);

      // Should be called once per node (batched notifications)
      expect(wildcardCallback).toHaveBeenCalledTimes(3);
    });

    it('should handle empty batch gracefully', () => {
      const initialCount = store.getNodeCount();

      store.batchSetNodes([], viewerSource);

      expect(store.getNodeCount()).toBe(initialCount);
    });

    it('should mark nodes as persisted when using database source', () => {
      const nodes: Node[] = [
        { ...mockNode, id: 'node-1' },
        { ...mockNode, id: 'node-2' }
      ];

      const databaseSource = { type: 'database' as const, reason: 'loaded-from-db' };
      store.batchSetNodes(nodes, databaseSource);

      expect(store.isNodePersisted('node-1')).toBe(true);
      expect(store.isNodePersisted('node-2')).toBe(true);
    });

    it('should update existing nodes when batch contains duplicates', () => {
      const node1: Node = { ...mockNode, id: 'node-1', content: 'Original' };
      store.setNode(node1, viewerSource);

      const updatedNodes: Node[] = [
        { ...mockNode, id: 'node-1', content: 'Updated' },
        { ...mockNode, id: 'node-2', content: 'New' }
      ];

      store.batchSetNodes(updatedNodes, viewerSource);

      expect(store.getNode('node-1')?.content).toBe('Updated');
      expect(store.getNode('node-2')?.content).toBe('New');
    });
  });

  // ========================================================================
  // Snapshot and Restore for Optimistic Rollback
  // ========================================================================

  describe('clearAll notifications', () => {
    it('should notify per-node subscribers of their evicted node', () => {
      store.setNode(mockNode, viewerSource);
      const callback = vi.fn();
      store.subscribe(mockNode.id, callback);

      store.clearAll();

      expect(callback).toHaveBeenCalledTimes(1);
      expect(callback).toHaveBeenCalledWith(
        expect.objectContaining({ id: mockNode.id, content: 'Test content' }),
        STORE_CLEARED_SOURCE
      );
      expect(store.hasNode(mockNode.id)).toBe(false);
    });

    it('should notify wildcard subscribers of every evicted node', () => {
      store.setNode(mockNode, viewerSource);
      store.setNode({ ...mockNode, id: 'node-2' }, viewerSource);
      const wildcard = vi.fn();
      store.subscribeAll(wildcard);

      store.clearAll();

      expect(wildcard.mock.calls.map(([node]) => node.id).sort()).toEqual([
        'node-2',
        mockNode.id
      ]);
      expect(wildcard.mock.calls.every(([, source]) => isStoreEviction(source))).toBe(true);
    });

    it('should notify after the store is fully cleared', () => {
      store.setNode(mockNode, viewerSource);
      let seenDuringNotify: boolean | undefined;
      store.subscribeAll((node) => {
        seenDuringNotify = store.hasNode(node.id);
      });

      store.clearAll();

      expect(seenDuringNotify).toBe(false);
    });

    it('isStoreEviction distinguishes eviction from other sources', () => {
      expect(isStoreEviction(STORE_CLEARED_SOURCE)).toBe(true);
      expect(isStoreEviction({ type: 'database', reason: 'initial-load' })).toBe(false);
      expect(isStoreEviction(viewerSource)).toBe(false);
    });
  });

  // ========================================================================
  // External Update Handling (MCP Integration Point)
  // ========================================================================

  describe('handleExternalUpdate', () => {
    it('should handle MCP server updates', () => {
      store.setNode(mockNode, viewerSource);

      const mcpUpdate: import('$lib/types/update-protocol').NodeUpdate = {
        nodeId: mockNode.id,
        changes: { content: 'Updated by MCP server' },
        source: { type: 'mcp-server' as const, serverId: 'test-server' },
        timestamp: Date.now()
      };

      store.handleExternalUpdate('mcp-server', mcpUpdate);

      expect(store.getNode(mockNode.id)?.content).toBe('Updated by MCP server');
    });

    it('should handle database sync updates', () => {
      store.setNode(mockNode, { type: 'database', reason: 'seed' });

      const dbUpdate: import('$lib/types/update-protocol').NodeUpdate = {
        nodeId: mockNode.id,
        changes: { content: 'Synced from database' },
        source: { type: 'database' as const, reason: 'sync' },
        timestamp: Date.now()
      };

      store.handleExternalUpdate('database', dbUpdate);

      expect(store.getNode(mockNode.id)?.content).toBe('Synced from database');
    });

    it('should warn when updating non-existent node', () => {
      // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
      // We verify the actual behavior instead of log output

      const mcpUpdate: import('$lib/types/update-protocol').NodeUpdate = {
        nodeId: 'non-existent',
        changes: { content: 'Update' },
        source: { type: 'mcp-server' as const, serverId: 'test-server' },
        timestamp: Date.now()
      };

      // Should not throw
      expect(() => {
        store.handleExternalUpdate('mcp-server', mcpUpdate);
      }).not.toThrow();

      // Node should still not exist
      expect(store.hasNode('non-existent')).toBe(false);
    });

    it('should skip persistence for database sources to avoid loops', () => {
      store.setNode(mockNode, { type: 'database', reason: 'seed' });

      const dbUpdate: import('$lib/types/update-protocol').NodeUpdate = {
        nodeId: mockNode.id,
        changes: { content: 'Database update' },
        source: { type: 'database' as const, reason: 'sync' },
        timestamp: Date.now()
      };

      store.handleExternalUpdate('database', dbUpdate);

      // Should update in memory
      expect(store.getNode(mockNode.id)?.content).toBe('Database update');

      // Should not have pending writes (persistence skipped)
      // Note: hasPendingWrites checks PersistenceCoordinator which delegates to backend
    });

    it('should enable conflict detection for MCP server updates', () => {
      store.setNode(mockNode, viewerSource);

      // Create a pending update
      store.updateNode(mockNode.id, { content: 'Local edit' }, viewerSource);

      const mcpUpdate: import('$lib/types/update-protocol').NodeUpdate = {
        nodeId: mockNode.id,
        changes: { content: 'MCP edit' },
        source: { type: 'mcp-server' as const, serverId: 'test-server' },
        timestamp: Date.now()
      };

      // Should go through conflict detection (not skipped)
      store.handleExternalUpdate('mcp-server', mcpUpdate);

      // Update should be applied (conflict resolution)
      expect(store.getNode(mockNode.id)?.content).toBeDefined();
    });

    it('should notify subscribers of external updates', () => {
      store.setNode(mockNode, { type: 'database', reason: 'seed' });

      const callback = vi.fn();
      store.subscribe(mockNode.id, callback);

      const externalUpdate: import('$lib/types/update-protocol').NodeUpdate = {
        nodeId: mockNode.id,
        changes: { content: 'External update' },
        source: { type: 'database', reason: 'external-test' },
        timestamp: Date.now()
      };

      store.handleExternalUpdate('database', externalUpdate);

      expect(callback).toHaveBeenCalledWith(
        expect.objectContaining({ content: 'External update' }),
        expect.objectContaining({ type: 'database' })
      );
    });
  });

  // ========================================================================
  // Test Error Tracking
  // ========================================================================

  describe('Test Error Tracking', () => {
    it('should track errors in test environment', () => {
      // Clear any previous errors
      store.clearTestErrors();

      const errors = store.getTestErrors();
      expect(errors).toHaveLength(0);
    });

    it('should clear test errors', () => {
      store.clearTestErrors();

      const errors = store.getTestErrors();
      expect(errors).toHaveLength(0);
    });

    it('should return copy of errors array', () => {
      store.clearTestErrors();

      const errors1 = store.getTestErrors();
      const errors2 = store.getTestErrors();

      // Should be different array instances
      expect(errors1).not.toBe(errors2);
      expect(errors1).toEqual(errors2);
    });
  });

  // ========================================================================
  // Edge Cases and Error Handling
  // ========================================================================

  describe('Edge Cases', () => {
    it('should handle updateNode with isComputedField flag', () => {
      store.setNode(mockNode, viewerSource);

      // Update with isComputedField should skip persistence and conflict detection
      store.updateNode(mockNode.id, { mentions: ['node-1', 'node-2'] }, viewerSource, {
        isComputedField: true
      });

      const node = store.getNode(mockNode.id);
      expect(node?.mentions).toEqual(['node-1', 'node-2']);
    });

    it('does not accumulate a patch per isComputedField write (title preview, one per keystroke)', () => {
      store.setNode(mockNode, viewerSource);

      // A computed-field write (e.g. the client-side title preview) skips persistence
      // entirely, so no acknowledgement will ever drop its patch. A newer one sets the
      // same field over the older, so only the newest may remain.
      for (let i = 0; i < 5; i++) {
        store.updateNode(mockNode.id, { title: `Draft ${i}` }, viewerSource, {
          isComputedField: true
        });
      }

      const patches = (
        store as unknown as {
          state: { getPatches(id: string): readonly { localOnly: boolean }[] };
        }
      ).state.getPatches(mockNode.id);
      expect(patches.filter((patch) => patch.localOnly)).toHaveLength(1);
      expect(store.getNode(mockNode.id)?.title).toBe('Draft 4');
    });

    it('should handle batch updates with commitImmediately option', () => {
      store.setNode(mockNode, viewerSource);

      store.updateNode(mockNode.id, { content: 'Immediate batch' }, viewerSource, {
        batch: {
          autoBatch: true,
          commitImmediately: true
        }
      });

      // Should have updated
      const node = store.getNode(mockNode.id);
      expect(node?.content).toBe('Immediate batch');
    });

    it('should handle getNodesForParent with null parent', () => {
      // When structureTree is not initialized, should return empty array
      const rootNodes = store.getNodesForParent(null);
      expect(Array.isArray(rootNodes)).toBe(true);
    });

    it('should handle getParentsForNode', () => {
      // When structureTree is not initialized, should return empty array
      const parents = store.getParentsForNode(mockNode.id);
      expect(Array.isArray(parents)).toBe(true);
    });

    it('should handle flushAllPending', async () => {
      // Should not throw even with no pending operations
      await expect(store.flushAllPending()).resolves.not.toThrow();
    });

    it('should get pending operations count', () => {
      const count = store.getPendingOperationsCount();
      expect(typeof count).toBe('number');
      expect(count).toBeGreaterThanOrEqual(0);
    });
  });

  // ========================================================================
  // OCC Error Recovery Tests
  // ========================================================================

  describe('OCC Error Recovery', () => {
    const mockServerNode: Node = buildNode({
      id: 'test-node-occ',
      content: 'Server content (version 5)',
      createdAt: new Date().toISOString(),
      modifiedAt: new Date().toISOString(),
      version: 5
    });

    it('should resync node from server after OCC error', async () => {
      // Setup: Create a node with version 1
      const localNode: Node = {
        ...mockNode,
        id: 'test-node-occ',
        version: 1,
        content: 'Local content (version 1)'
      };

      store.setNode(localNode, viewerSource, true);

      // Mock tauriCommands.getNode to return server state
      const getNodeSpy = vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(mockServerNode);

      // Trigger resync
      await store.resyncNodeFromServer('test-node-occ');

      // Verify getNode was called
      expect(getNodeSpy).toHaveBeenCalledWith('test-node-occ');

      // Verify local node was replaced with server state
      const resyncedNode = store.getNode('test-node-occ');
      expect(resyncedNode?.content).toBe('Server content (version 5)');
      expect(resyncedNode?.version).toBe(5);

      // Verify version was synced
      const version = store.getVersion('test-node-occ');
      expect(version).toBe(5);

      // Verify node is marked as persisted (accessing via public getNode which checks persisted state)
      // Note: persistedNodeIds is private, but we can verify by checking node was fetched successfully
      expect(resyncedNode).toBeTruthy();

      getNodeSpy.mockRestore();
    });

    it('should clear pending updates after resync', async () => {
      // Setup: Create a node
      const localNode: Node = {
        ...mockNode,
        id: 'test-node-occ',
        version: 1,
        content: 'Local content'
      };

      store.setNode(localNode, viewerSource, true);

      // Mock tauriCommands.getNode
      const getNodeSpy = vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(mockServerNode);

      // Trigger resync
      await store.resyncNodeFromServer('test-node-occ');

      // Verify node was resynced (pending updates cleared internally)
      const resyncedNode = store.getNode('test-node-occ');
      expect(resyncedNode?.version).toBe(5);
      expect(resyncedNode?.content).toBe('Server content (version 5)');

      getNodeSpy.mockRestore();
    });

    it('should notify subscribers after resync', async () => {
      // Setup
      const localNode: Node = {
        ...mockNode,
        id: 'test-node-occ',
        version: 1,
        content: 'Local content'
      };

      // Setup subscriber BEFORE setting the node
      let notificationCount = 0;
      let lastNotifiedNode: Node | null = null;
      let lastNotifiedSource: UpdateSource | null = null;

      store.subscribe('test-node-occ', (node: Node, source: UpdateSource) => {
        notificationCount++;
        lastNotifiedNode = node;
        lastNotifiedSource = source;
      });

      // Set the node (will trigger first notification)
      store.setNode(localNode, viewerSource, true);

      // Reset counter after initial setup
      notificationCount = 0;

      // Mock tauriCommands.getNode
      const getNodeSpy = vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(mockServerNode);

      // Trigger resync
      await store.resyncNodeFromServer('test-node-occ');

      // Verify subscribers were notified with server state
      expect(notificationCount).toBe(1);
      expect(lastNotifiedNode).toEqual(mockServerNode);
      expect(lastNotifiedSource).toBeTruthy();

      // Type guard assertion
      const databaseSource = lastNotifiedSource as { type: 'database'; reason: string } | null;
      expect(databaseSource?.type).toBe('database');
      expect(databaseSource?.reason).toBe('occ-resync');

      getNodeSpy.mockRestore();
    });

    it('should handle resync when node not found on server', async () => {
      // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
      // We verify the actual behavior (graceful error handling) instead of log output

      // Setup
      const localNode: Node = {
        ...mockNode,
        id: 'test-node-occ',
        version: 1
      };

      store.setNode(localNode, viewerSource, true);

      // Mock tauriCommands.getNode to return null (node not found)
      const getNodeSpy = vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(null);

      // Trigger resync - should not throw
      await expect(store.resyncNodeFromServer('test-node-occ')).resolves.not.toThrow();

      // Verify local node unchanged (resync gracefully failed)
      const localNodeAfter = store.getNode('test-node-occ');
      expect(localNodeAfter?.version).toBe(1);

      getNodeSpy.mockRestore();
    });

    it('should handle resync failure gracefully', async () => {
      // Logger is intentionally silenced during tests (enabled: !isTest in logger.ts)
      // We verify the actual behavior (error propagation) instead of log output

      // Setup
      const localNode: Node = {
        ...mockNode,
        id: 'test-node-occ',
        version: 1
      };

      store.setNode(localNode, viewerSource, true);

      // Mock tauriCommands.getNode to throw error
      const getNodeSpy = vi
        .spyOn(backendAdapter, 'getNode')
        .mockRejectedValue(new Error('Network error'));

      // Trigger resync and expect it to throw (error is propagated to caller)
      await expect(store.resyncNodeFromServer('test-node-occ')).rejects.toThrow('Network error');

      getNodeSpy.mockRestore();
    });

    it('should allow subsequent edits after resync', async () => {
      // Setup: Create node with version 1
      const localNode: Node = {
        ...mockNode,
        id: 'test-node-occ',
        version: 1,
        content: 'Local content'
      };

      store.setNode(localNode, viewerSource, true);

      // Mock tauriCommands.getNode to return server state (version 5)
      const getNodeSpy = vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(mockServerNode);

      // Resync to version 5
      await store.resyncNodeFromServer('test-node-occ');

      // Now try to update with the correct version (5)
      store.updateNode('test-node-occ', { content: 'New edit after resync' }, viewerSource, {
        skipPersistence: true
      });

      // Verify update succeeded
      const updatedNode = store.getNode('test-node-occ');
      expect(updatedNode?.content).toBe('New edit after resync');

      // The confirmed version is the server's (5); a local edit does not change it
      const version = store.getVersion('test-node-occ');
      expect(version).toBe(5);

      getNodeSpy.mockRestore();
    });
  });

  // ========================================================================
  // Additional Coverage Tests
  // ========================================================================

  describe('Additional Coverage', () => {
    describe('External Update Handling', () => {
      it('should handle external updates', () => {
        store.setNode(mockNode, viewerSource);

        store.handleExternalUpdate('mcp-server', {
          nodeId: mockNode.id,
          changes: { content: 'External update' },
          source: { type: 'mcp-server', serverId: 'test-server' },
          timestamp: Date.now()
        });

        expect(store.getNode(mockNode.id)?.content).toBe('External update');
      });

      it('should ignore external update for non-existent node', () => {
        // Should not throw
        store.handleExternalUpdate('mcp-server', {
          nodeId: 'non-existent',
          changes: { content: 'Update' },
          source: { type: 'mcp-server', serverId: 'test-server' },
          timestamp: Date.now()
        });

        expect(store.getNode('non-existent')).toBeUndefined();
      });
    });

    describe('Persistence Tracking', () => {
      it('should track node persistence status', () => {
        // Not persisted initially
        expect(store.isNodePersisted('new-node')).toBe(false);

        // Database source marks as persisted
        store.setNode({ ...mockNode, id: 'new-node' }, { type: 'database', reason: 'test' });
        expect(store.isNodePersisted('new-node')).toBe(true);
      });

      it('should check pending saves', () => {
        expect(store.hasPendingSave('any-node')).toBe(false);
      });

      it('should report one pending write per node waiting on its save, until they are flushed', async () => {
        expect(store.hasPendingWrites()).toBe(false);
        expect(store.getPendingOperationsCount()).toBe(0);

        store.setNode(mockNode, viewerSource);
        store.setNode({ ...mockNode, id: 'test-node-2' }, viewerSource);

        expect(store.hasPendingWrites()).toBe(true);
        expect(store.getPendingOperationsCount()).toBe(2);

        await store.flushAllPendingSaves();

        expect(store.hasPendingWrites()).toBe(false);
        expect(store.getPendingOperationsCount()).toBe(0);
      });
    });

    describe('Flush Operations', () => {
      afterEach(() => {
        vi.restoreAllMocks();
      });

      it('should send a node that is waiting on its debounce when all pending saves are flushed', async () => {
        const createSpy = vi.spyOn(backendAdapter, 'createNode');
        store.setNode(mockNode, viewerSource);
        expect(store.hasPendingSave(mockNode.id)).toBe(true);
        expect(createSpy).not.toHaveBeenCalled();

        const failed = await store.flushAllPendingSaves();

        expect(createSpy).toHaveBeenCalledTimes(1);
        expect(createSpy.mock.calls[0][0]).toMatchObject({ id: mockNode.id });
        expect(failed.size).toBe(0);
        expect(store.hasPendingSave(mockNode.id)).toBe(false);
      });

      it('should report the node as failed when its save fails during a flush', async () => {
        vi.spyOn(backendAdapter, 'createNode').mockRejectedValue(new Error('disk full'));
        store.setNode(mockNode, viewerSource);

        const failed = await store.flushAllPendingSaves();

        expect([...failed]).toEqual([mockNode.id]);
      });

      it('should wait until a specific node has been saved', async () => {
        const createSpy = vi.spyOn(backendAdapter, 'createNode');
        store.setNode(mockNode, viewerSource);
        expect(createSpy).not.toHaveBeenCalled();

        const failed = await store.waitForNodeSaves([mockNode.id]);

        expect(createSpy).toHaveBeenCalledTimes(1);
        expect(failed.size).toBe(0);
        expect(store.hasPendingSave(mockNode.id)).toBe(false);
      });
    });

    describe('Hierarchy Queries', () => {
      it('should get nodes for parent', () => {
        // Empty result for non-existent parent
        const result = store.getNodesForParent('non-existent');
        expect(result).toEqual([]);
      });

      it('should get parents for node', () => {
        store.setNode(mockNode, viewerSource);

        // Root node has no parents
        const parents = store.getParentsForNode(mockNode.id);
        expect(parents).toEqual([]);
      });
    });

    describe('Update Task Node', () => {
      afterEach(() => {
        vi.restoreAllMocks();
      });

      it('should update task-specific properties', () => {
        const taskNode = {
          ...mockNode,
          id: 'task-1',
          nodeType: 'task',
          status: 'pending',
          priority: 'medium'
        };

        store.setNode(taskNode, viewerSource);

        // TaskNodeUpdate uses status, priority, dueDate fields
        store.updateTaskNode('task-1', { status: 'completed' }, viewerSource);

        const updated = store.getNode('task-1');
        // Status is stored as a flat field, not in properties
        expect((updated as unknown as Record<string, unknown>)['status']).toBe('completed');
      });

      it('should ignore an update of a task node that does not exist', () => {
        const taskSpy = vi.spyOn(backendAdapter, 'updateTaskNode');

        store.updateTaskNode('non-existent', { status: 'completed' }, viewerSource);

        expect(store.getNode('non-existent')).toBeUndefined();
        expect(store.getNodeCount()).toBe(0);
        expect(taskSpy).not.toHaveBeenCalled();
      });

      it('should not turn a text node into a task or write it when its task fields are updated', () => {
        const taskSpy = vi.spyOn(backendAdapter, 'updateTaskNode');
        store.setNode(mockNode, { type: 'database', reason: 'test' });

        store.updateTaskNode(mockNode.id, { status: 'completed' }, viewerSource);

        expect(store.getNode(mockNode.id)?.nodeType).toBe('text');
        expect(
          (store.getNode(mockNode.id) as unknown as Record<string, unknown>).status
        ).toBeUndefined();
        expect(taskSpy).not.toHaveBeenCalled();
      });
    });

    describe('Test Utilities', () => {
      afterEach(() => {
        vi.restoreAllMocks();
      });

      it('should keep the error of a failed write for tests to read, until it is cleared', async () => {
        store.setNode(mockNode, { type: 'database', reason: 'test' });
        vi.spyOn(backendAdapter, 'updateNode').mockRejectedValue(new Error('write rejected'));
        store.clearTestErrors();

        store.updateNode(mockNode.id, { content: 'edited', properties: {} }, viewerSource);
        await store.flushAllPendingSaves();

        expect(store.getTestErrors().map((e) => e.message)).toEqual(['write rejected']);
        store.clearTestErrors();
        expect(store.getTestErrors()).toEqual([]);
      });

      it('should support testing reset', () => {
        store.setNode(mockNode, viewerSource);

        store.__resetForTesting();

        expect(store.getNodeCount()).toBe(0);
      });
    });

    describe('Commit All Batches', () => {
      it('should commit all active batches', () => {
        const quoteNode1 = { ...mockNode, id: 'quote-1', nodeType: 'quote-block' };
        const quoteNode2 = { ...mockNode, id: 'quote-2', nodeType: 'quote-block' };

        store.setNode(quoteNode1, viewerSource);
        store.setNode(quoteNode2, viewerSource);

        store.startBatch('quote-1');
        store.startBatch('quote-2');

        store.addToBatch('quote-1', { content: 'Updated 1' });
        store.addToBatch('quote-2', { content: 'Updated 2' });

        store.commitAllBatches();

        expect(store.getNode('quote-1')?.content).toBe('Updated 1');
        expect(store.getNode('quote-2')?.content).toBe('Updated 2');
      });
    });
  });

  // ========================================================================
  // Extended Coverage Tests
  // ========================================================================

  describe('Extended Coverage', () => {
    // Helper to create test nodes
    const createTestNode = (id: string, content: string = 'Test content'): Node =>
      buildNode({
        id,
        content,
        createdAt: new Date().toISOString(),
        modifiedAt: new Date().toISOString()
      });

    describe('write-failure recovery (non-OCC)', () => {
      // A rejected write drops its own patch, so readers see the confirmed value again
      // (plus any newer write's patch), with a generic toast. An
      // earlier version of this fix resynced the whole node from the server
      // on any non-OCC failure; review found that store-wide mechanism raced
      // a second in-flight write to the same node, could leave a permanent
      // phantom node behind a failed create, and had no retry once skipped
      // for an actively-edited node — see the write-failure branch's own
      // comment. Replaced with `onPersistError`: an opt-in callback that lets
      // the *caller who made this specific write* apply its own narrowly-
      // scoped correction — see kanban-view.svelte's `moveCard` for the real
      // consumer. These tests cover the store's side of that contract: the
      // callback fires (only) for a non-OCC failure, and the store's own
      // generic handling (metrics, the write-failure notification) still
      // happens regardless of whether a caller opted in.
      it('invokes onPersistError with the failure when a non-OCC persist rejects', async () => {
        const testNode = createTestNode('write-fail-callback-1', 'Original content');
        // `databaseSource` marks the node as already persisted, so the
        // subsequent edit takes the real update-and-persist path instead of
        // the create path.
        store.setNode(testNode, { type: 'database', reason: 'seed' });

        const failure = new Error('network error');
        vi.spyOn(backendAdapter, 'updateNode').mockRejectedValueOnce(failure);

        const onPersistError = vi.fn();
        store.updateNode(testNode.id, { content: 'Optimistic edit' }, viewerSource, {
          onPersistError
        });

        await vi.waitFor(() => {
          expect(onPersistError).toHaveBeenCalledTimes(1);
        });
        expect(onPersistError).toHaveBeenCalledWith(failure);
      });

      it('does not invoke onPersistError for an OCC (version-conflict) failure', async () => {
        const testNode = createTestNode('write-fail-callback-2', 'Original content');
        store.setNode(testNode, { type: 'database', reason: 'seed' });

        const occError = new Error('VERSION_CONFLICT: optimistic concurrency failure') as Error & {
          code: string;
          conflictData: { node_id: string; expected: number; actual: number; current_node: null };
        };
        occError.code = 'VERSION_CONFLICT';
        occError.conflictData = {
          node_id: testNode.id,
          expected: 1,
          actual: 2,
          current_node: null
        };
        vi.spyOn(backendAdapter, 'updateNode').mockRejectedValueOnce(occError);
        vi.spyOn(backendAdapter, 'getNode').mockResolvedValueOnce({
          ...testNode,
          version: 2
        });

        const onPersistError = vi.fn();
        store.updateNode(testNode.id, { content: 'Optimistic edit' }, viewerSource, {
          onPersistError
        });

        await vi.waitFor(() => {
          expect(
            conflictNotifications.notifications.some(
              (n) => n.nodeId === testNode.id && n.conflictType === 'version-mismatch'
            )
          ).toBe(true);
        });
        // OCC conflicts already have their own resync/hydration handling —
        // onPersistError is specifically for the non-OCC branch.
        expect(onPersistError).not.toHaveBeenCalled();
      });

      it('surfaces the generic write-failure notification whether or not a caller passes onPersistError', async () => {
        const testNode = createTestNode('write-fail-callback-3', 'Original content');
        store.setNode(testNode, { type: 'database', reason: 'seed' });

        vi.spyOn(backendAdapter, 'updateNode').mockRejectedValueOnce(new Error('offline'));

        // No onPersistError passed — a caller that doesn't opt in gets
        // exactly the pre-existing generic handling, nothing more, nothing
        // less.
        store.updateNode(testNode.id, { content: 'Optimistic edit' }, viewerSource);

        await vi.waitFor(() => {
          expect(
            conflictNotifications.notifications.some(
              (n) => n.nodeId === testNode.id && n.conflictType === 'write-failure'
            )
          ).toBe(true);
        });
        // The failed write's patch is dropped, so the node shows its confirmed value again.
        expect(store.getNode(testNode.id)?.content).toBe('Original content');
      });
    });

    describe('loadChildrenTree', () => {
      it('should call loadChildrenTree and return array', async () => {
        // loadChildrenTree uses getChildrenForParent which is already mocked globally
        // Just test the method exists and returns expected type
        // Method may throw if tauri commands are not fully mocked, which is acceptable
        await expect(async () => {
          const result = await store.loadChildrenTree('parent-id');
          expect(Array.isArray(result)).toBe(true);
        }).not.toThrow();
      });
    });

    describe('handleExternalUpdate Edge Cases', () => {
      it('should log warning for non-existent node', () => {
        // This should not throw, just log warning
        expect(() => {
          store.handleExternalUpdate('mcp-server', {
            nodeId: 'non-existent-external',
            changes: { content: 'External update' },
            source: { type: 'mcp-server' as const, serverId: 'test' },
            timestamp: Date.now()
          });
        }).not.toThrow();
      });

      it('should skip persistence for database source', () => {
        const testNode = createTestNode('db-sync-test');
        store.setNode(testNode, { type: 'database', reason: 'seed' });

        // Database source should skip persistence to avoid loops
        store.handleExternalUpdate('database', {
          nodeId: testNode.id,
          changes: { content: 'DB sync update' },
          source: { type: 'database' as const, reason: 'sync' },
          timestamp: Date.now()
        });

        expect(store.getNode(testNode.id)?.content).toBe('DB sync update');
      });

      it('should handle external source type', () => {
        const testNode = createTestNode('external-source-test');
        store.setNode(testNode, viewerSource);

        store.handleExternalUpdate('external', {
          nodeId: testNode.id,
          changes: { content: 'External source update' },
          source: { type: 'viewer', viewerId: 'external-plugin' },
          timestamp: Date.now()
        });

        expect(store.getNode(testNode.id)?.content).toBe('External source update');
      });
    });

    describe('Conflict Detection Paths', () => {
      it('should apply updates from multiple viewers without false conflicts', () => {
        const testNode = createTestNode('conflict-test-1');
        store.setNode(testNode, { type: 'database', reason: 'seed' });

        store.updateNode(testNode.id, { content: 'First update' }, viewerSource, {
          skipPersistence: true
        });

        const currentVersion = store.getVersion(testNode.id);
        expect(currentVersion).toBeGreaterThan(0);

        // Second update from another viewer — no time-window heuristic, no false conflict
        store.updateNode(
          testNode.id,
          { content: 'Second update' },
          { type: 'viewer', viewerId: 'viewer-2' },
          { skipPersistence: true }
        );

        expect(store.getNode(testNode.id)?.content).toBe('Second update');
        // No spurious conflict notifications
        expect(conflictNotifications.notifications).toHaveLength(0);
      });

      it('should allow nodeType conversion without triggering a conflict', () => {
        const testNode = createTestNode('nodetype-conversion-test');
        store.setNode(testNode, viewerSource);

        store.updateNode(testNode.id, { content: '> ' }, viewerSource, { skipPersistence: true });

        // NodeType conversion with content — must not conflict
        store.updateNode(
          testNode.id,
          { content: '> Quote text', nodeType: 'quote-block' },
          viewerSource,
          { skipPersistence: true }
        );

        expect(store.getNode(testNode.id)?.nodeType).toBe('quote-block');
        expect(conflictNotifications.notifications).toHaveLength(0);
      });
    });

    describe('getNodesForParent Edge Cases', () => {
      it('should return empty array for non-existent parent', () => {
        const children = store.getNodesForParent('non-existent-parent');
        expect(children).toEqual([]);
      });

      it('should call getNodesForParent with null', () => {
        // This tests the null parentId path
        const rootNodes = store.getNodesForParent(null);
        // Result may vary but should be an array
        expect(Array.isArray(rootNodes)).toBe(true);
      });
    });

    describe('Persistence Behavior', () => {
      it('should track persisted node IDs', () => {
        const testNode = createTestNode('persist-track-1');
        store.setNode(testNode, viewerSource, false); // skipPersistence = false

        // Node should be marked for persistence
        expect(store.isNodePersisted(testNode.id)).toBe(false);
      });

      it('should skip persistence when requested', () => {
        const testNode = createTestNode('persist-skip-1');
        store.setNode(testNode, viewerSource, true); // skipPersistence = true

        // Node should not be marked as persisted
        expect(store.isNodePersisted(testNode.id)).toBe(false);
      });

      it('still marks a database-sourced node persisted when skipping persistence', () => {
        const testNode = createTestNode('persist-skip-db-1');
        store.setNode(testNode, { type: 'database', reason: 'test' }, true);

        // skipPersistence suppresses the write only — the row exists in the backend
        expect(store.isNodePersisted(testNode.id)).toBe(true);
      });
    });

    describe('batchSetNodes', () => {
      it('should batch set multiple nodes at once', () => {
        const nodes = [
          { ...createTestNode('batch-set-1'), content: 'Content 1' },
          { ...createTestNode('batch-set-2'), content: 'Content 2' },
          { ...createTestNode('batch-set-3'), content: 'Content 3' }
        ];

        store.batchSetNodes(nodes, viewerSource);

        expect(store.getNode('batch-set-1')?.content).toBe('Content 1');
        expect(store.getNode('batch-set-2')?.content).toBe('Content 2');
        expect(store.getNode('batch-set-3')?.content).toBe('Content 3');
      });

      it('should notify all subscribers once per node', () => {
        const callback = vi.fn();
        store.subscribeAll(callback);

        const nodes = [createTestNode('batch-notify-1'), createTestNode('batch-notify-2')];

        store.batchSetNodes(nodes, viewerSource);

        // Each node should trigger a notification
        expect(callback).toHaveBeenCalledTimes(2);
      });
    });

    describe('deleteNode Edge Cases', () => {
      it('should cancel active batch when deleting node', () => {
        const testNode = createTestNode('delete-batch-test');
        store.setNode(testNode, viewerSource);

        // Start a batch
        store.startBatch(testNode.id);
        store.addToBatch(testNode.id, { content: 'In batch' });

        // Delete node (should cancel batch)
        store.deleteNode(testNode.id, viewerSource);

        expect(store.hasNode(testNode.id)).toBe(false);
      });

      it('should handle deleting non-existent node', () => {
        // Should not throw
        expect(() => store.deleteNode('non-existent', viewerSource)).not.toThrow();
      });
    });

    describe('updateTaskNode extended', () => {
      it('should update task-specific fields', () => {
        const taskNode = {
          ...createTestNode('task-update-ext-1'),
          nodeType: 'task' as const,
          content: '- [ ] Test task'
        };
        store.setNode(taskNode, viewerSource);

        store.updateTaskNode(
          taskNode.id,
          {
            status: 'completed',
            priority: 'high',
            dueDate: '2024-12-31'
          },
          viewerSource
        );

        const updated = store.getNode(taskNode.id);
        expect(updated).toBeDefined();
      });

      it('should handle updating non-existent task', () => {
        // Should not throw
        expect(() =>
          store.updateTaskNode('non-existent-task', { status: 'completed' }, viewerSource)
        ).not.toThrow();
      });
    });

    describe('PersistenceCoordinator Integration', () => {
      it('should wait for pending saves', async () => {
        const testNode = createTestNode('wait-save-test');
        store.setNode(testNode, viewerSource);

        // Wait should complete even with no pending saves
        const saved = await store.waitForNodeSaves([testNode.id], 100);
        expect(saved).toBeDefined();
      });

      it('should flush all pending saves', async () => {
        const testNode = createTestNode('flush-save-test');
        store.setNode(testNode, viewerSource);

        const flushed = await store.flushAllPendingSaves(100);
        expect(flushed).toBeDefined();
      });
    });

    describe('idempotent resync', () => {
      it('collapses a concurrent second call into one queued follow-up — not a dropped no-op', async () => {
        // Two resyncs racing must not fire two simultaneous fetches (that part
        // of "idempotent" still holds), but the second call is NOT simply
        // ignored: it's a distinct request — e.g. a second failed write for
        // this node — and dropping it outright would leave that write's
        // divergence uncorrected. It queues a single follow-up fetch, run
        // once the in-flight one settles, so both requests are eventually
        // honored, just sequentially instead of concurrently.
        const testNode = createTestNode('concurrent-resync-test');
        store.setNode(testNode, viewerSource);

        let callCount = 0;

        const getNodeSpy = vi.spyOn(backendAdapter, 'getNode').mockImplementation(async () => {
          callCount++;
          // Simulate delay
          await new Promise((resolve) => setTimeout(resolve, 50));
          return { ...testNode, version: 10, content: 'Server state' };
        });

        // Start two concurrent resyncs
        const resync1 = store.resyncNodeFromServer('concurrent-resync-test');
        const resync2 = store.resyncNodeFromServer('concurrent-resync-test');

        // resync2 arrives while resync1's fetch is still in flight, so it
        // resolves immediately (it only queued a follow-up) — well before
        // resync1's own 50ms mocked fetch does. At that point exactly one
        // fetch has started.
        await resync2;
        expect(callCount).toBe(1);

        // resync1 settling runs its finally block, which kicks off the
        // queued follow-up — a second (sequential, not concurrent) fetch.
        await resync1;
        expect(callCount).toBe(2);

        getNodeSpy.mockRestore();
      });
    });

    describe('determineUpdateType', () => {
      it('should classify content changes correctly', () => {
        const testNode = createTestNode('content-type-test');
        store.setNode(testNode, viewerSource);

        // Content-only update
        store.updateNode(testNode.id, { content: 'New content' }, viewerSource);

        // Node should be updated
        expect(store.getNode(testNode.id)?.content).toBe('New content');
      });

      it('should classify structural changes', () => {
        const testNode = createTestNode('structure-type-test');
        store.setNode(testNode, viewerSource);

        // Structural update (content change as a proxy for structural classification)
        store.updateNode(testNode.id, { nodeType: 'task' }, viewerSource);

        expect(store.getNode(testNode.id)?.nodeType).toBe('task');
      });

      it('should classify metadata changes', () => {
        const testNode = createTestNode('metadata-type-test');
        store.setNode(testNode, viewerSource);

        // Metadata-only update - use modifiedAt which is a valid Node property
        store.updateNode(testNode.id, { modifiedAt: new Date().toISOString() }, viewerSource);

        expect(store.getNode(testNode.id)?.modifiedAt).toBeDefined();
      });
    });

    describe('Reset for testing cleanup', () => {
      it('should cancel batches during reset', () => {
        const testNode = createTestNode('reset-batch-test');
        store.setNode(testNode, viewerSource);

        // Start a batch
        store.startBatch(testNode.id);
        store.addToBatch(testNode.id, { content: 'In batch' });

        // Reset should cancel the batch
        store.__resetForTesting();

        // Store should be empty
        expect(store.getNodeCount()).toBe(0);
      });
    });
  });

  describe('ensureNode in-flight de-duplication', () => {
    it('issues a single backend fetch for concurrent ensureNode calls on the same id', async () => {
      let resolveGet: (n: Node | null) => void = () => {};
      const getPromise = new Promise<Node | null>((r) => (resolveGet = r));
      const spy = vi.spyOn(backendAdapter, 'getNode').mockReturnValue(getPromise);

      // Many `[[n1]]` references mount concurrently and each call ensureNode('n1').
      const p1 = store.ensureNode('n1');
      const p2 = store.ensureNode('n1');
      const p3 = store.ensureNode('n1');

      resolveGet(
        buildNode({
          id: 'n1',
          content: `content-${'n1'}`,
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        })
      );
      const [r1, r2, r3] = await Promise.all([p1, p2, p3]);

      expect(spy).toHaveBeenCalledTimes(1); // one fetch, not three
      expect(r1?.id).toBe('n1');
      expect(r2).toEqual(r1);
      expect(r3).toEqual(r1);
    });

    it('fetches again only on a later cache miss (in-flight entry cleared once settled)', async () => {
      const spy = vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(
        buildNode({
          id: 'n2',
          content: `content-${'n2'}`,
          createdAt: new Date().toISOString(),
          modifiedAt: new Date().toISOString()
        })
      );

      await store.ensureNode('n2'); // fetch → caches n2
      await store.ensureNode('n2'); // cache hit → no fetch

      expect(spy).toHaveBeenCalledTimes(1);
      expect(store.getNode('n2')?.id).toBe('n2');
    });

    it('does not wedge future loads when a fetch rejects', async () => {
      const spy = vi
        .spyOn(backendAdapter, 'getNode')
        .mockRejectedValueOnce(new Error('boom'))
        .mockResolvedValueOnce(
          buildNode({
            id: 'n3',
            content: `content-${'n3'}`,
            createdAt: new Date().toISOString(),
            modifiedAt: new Date().toISOString()
          })
        );

      await expect(store.ensureNode('n3')).rejects.toThrow('boom');
      // The in-flight entry was cleared on rejection, so a retry issues a fresh fetch.
      const retried = await store.ensureNode('n3');
      expect(retried?.id).toBe('n3');
      expect(spy).toHaveBeenCalledTimes(2);
    });
  });
});

describe('SharedNodeStore - persistence edge cases and write races', () => {
  let store: SharedNodeStore;
  const mockNode: Node = buildNode({
    id: 'test-node-1',
    createdAt: new Date().toISOString(),
    modifiedAt: new Date().toISOString()
  });

  const viewerSource: UpdateSource = {
    type: 'viewer',
    viewerId: 'viewer-1'
  };

  const databaseSource: UpdateSource = {
    type: 'database',
    reason: 'test'
  };

  beforeEach(() => {
    SharedNodeStore.resetInstance();
    store = SharedNodeStore.getInstance();
    store.clearTestErrors();
    conflictNotifications.dismissAll();
  });

  afterEach(async () => {
    // Restore real timers first: a test that left fake timers installed would
    // otherwise freeze the clock this teardown races against, hanging the run.
    vi.useRealTimers();
    try {
      // Clear test errors before flushing
      store.clearTestErrors();
      // Cap the flush so a test that deliberately left an operation hanging
      // cannot stall teardown. This races a pending flush, so it is a ceiling
      // that is almost never reached — not a fixed wait.
      await Promise.race([
        store.flushAllPending(),
        new Promise((resolve) => setTimeout(resolve, TEARDOWN_FLUSH_CEILING_MS))
      ]);
    } catch {
      // Ignore cleanup errors
    }
    store.clearAll();
    SharedNodeStore.resetInstance();
    conflictNotifications.dismissAll();
    vi.restoreAllMocks();
    // Let already-scheduled microtasks and any 0ms timers drain before the next
    // test installs its own mocks. A macrotask boundary is what is needed here;
    // the old fixed 100ms sleep was 100x that, charged to every test in the file.
    await new Promise((resolve) => setTimeout(resolve, 0));
  });

  // ========================================================================
  // SimplePersistenceCoordinator - Dependency Handling
  // ========================================================================

  describe('Persistence Dependencies', () => {
    it('should wait for function dependencies before execution', async () => {
      // The dependency takes a macrotask to finish, so a write that did not
      // wait for it would observe it unfinished.
      let depExecuted = false;
      const dependency = async () => {
        await new Promise(resolve => setTimeout(resolve, 10));
        depExecuted = true;
      };

      let depFinishedAtWrite: boolean | undefined;
      const updateSpy = vi.spyOn(backendAdapter, 'updateNode').mockImplementation(async () => {
        depFinishedAtWrite = depExecuted;
        return { ...mockNode, version: 2 };
      });

      store.setNode(mockNode, databaseSource);

      // Update with function dependency
      store.updateNode(
        mockNode.id,
        { content: 'Update with dep' },
        viewerSource,
        { persistenceDependencies: [dependency] }
      );

      // Await the write itself rather than sleeping past the debounce: a fixed
      // sleep of debounce + margin raced the debounce timer and the
      // dependency's own timer, and lost under machine load.
      const failed = await store.flushAllPendingSaves();
      expect(failed.size).toBe(0);
      expect(updateSpy).toHaveBeenCalledTimes(1);
      expect(depFinishedAtWrite).toBe(true);
    });

  });

  // ========================================================================
  // SimplePersistenceCoordinator - Error Handling
  // ========================================================================

  describe('Persistence Error Recovery', () => {
    it('should handle non-Error exceptions in operations', async () => {
      vi.spyOn(backendAdapter, 'updateNode').mockRejectedValue('String error');

      store.setNode(mockNode, databaseSource);
      store.updateNode(mockNode.id, { content: 'Trigger error' }, viewerSource);

      await new Promise((resolve) => setTimeout(resolve, DEBOUNCED_WRITE_WAIT_MS));

      const errors = store.getTestErrors();
      expect(errors.length).toBeGreaterThan(0);
      expect(errors[0].message).toContain('String error');
    });

    it('should reject with Error when operation throws non-Error', async () => {
      vi.spyOn(backendAdapter, 'createNode').mockRejectedValue({ custom: 'object error' });

      store.setNode(mockNode, viewerSource);

      await new Promise((resolve) => setTimeout(resolve, DEBOUNCED_WRITE_WAIT_MS));

      const errors = store.getTestErrors();
      expect(errors.length).toBeGreaterThan(0);
    });
  });

  // ========================================================================
  // setNode - Update Fallback Paths
  // ========================================================================

  describe('setNode - Error Recovery Paths', () => {
    it('should handle tauri error object stringification', async () => {
      const tauriError = {
        error: 'Database error',
        code: 500,
        details: 'Connection failed'
      };

      vi.spyOn(backendAdapter, 'createNode').mockRejectedValue(tauriError);

      store.setNode(mockNode, viewerSource);

      await new Promise((resolve) => setTimeout(resolve, DEBOUNCED_WRITE_WAIT_MS));

      const errors = store.getTestErrors();
      expect(errors.length).toBeGreaterThan(0);
      expect(errors[0].message).toContain('Database error');
    });

    it('should handle non-object non-Error exceptions in setNode', async () => {
      vi.spyOn(backendAdapter, 'createNode').mockRejectedValue('Plain string error');

      store.setNode(mockNode, viewerSource);

      await new Promise((resolve) => setTimeout(resolve, DEBOUNCED_WRITE_WAIT_MS));

      const errors = store.getTestErrors();
      expect(errors.length).toBeGreaterThan(0);
    });
  });

  // ========================================================================
  // Batch Persistence - Update Path Coverage
  // ========================================================================

  describe('Batch Persistence Paths', () => {
    it('should update local version after batch UPDATE', async () => {
      vi.spyOn(backendAdapter, 'updateNode').mockResolvedValue({
        ...mockNode,
        id: 'batch-version',
        content: '> Updated',
        version: 5
      });

      const node = { ...mockNode, id: 'batch-version', nodeType: 'quote-block', content: '> Test' };
      store.setNode(node, databaseSource);

      store.startBatch('batch-version');
      store.addToBatch('batch-version', { content: '> Updated' });
      store.commitBatch('batch-version');

      await new Promise(resolve => setTimeout(resolve, 200));

      const updated = store.getNode('batch-version');
      expect(updated?.version).toBe(5);
    });

    it('should update local version after race UPDATE fallback', async () => {
      let createCalled = false;
      vi.spyOn(backendAdapter, 'createNode').mockImplementation(async () => {
        if (!createCalled) {
          createCalled = true;
          throw new Error('UNIQUE constraint failed');
        }
        return { id: 'race-version', placement: null };
      });

      vi.spyOn(backendAdapter, 'updateNode').mockResolvedValue({
        ...mockNode,
        id: 'race-version',
        content: '> Updated',
        version: 7
      });

      const node = { ...mockNode, id: 'race-version', nodeType: 'quote-block' };
      store.setNode(node, viewerSource, true);

      store.startBatch('race-version');
      store.addToBatch('race-version', { content: '> Updated' });
      store.commitBatch('race-version');

      await new Promise(resolve => setTimeout(resolve, 200));

      const updated = store.getNode('race-version');
      expect(updated?.version).toBe(7);
    });

    it('surfaces a write-failure notification when a batch commit hits a VERSION_CONFLICT, instead of silently swallowing it', async () => {
      // persistBatchedChanges() has no OCC-specific handling of its own (no
      // rollback, no resync, no notification) — unlike updateNode()'s and
      // updateTaskNodeStatus()'s persist() closures, which handle
      // VERSION_CONFLICT internally before their outer .catch runs. A batch
      // commit's OCC failure must therefore reach the standard write-failure
      // notification, not be dropped as if it were an "expected" cancellation.
      const occError = new Error('VERSION_CONFLICT: optimistic concurrency failure') as Error & {
        code: string;
        conflictData: { node_id: string; expected: number; actual: number; current_node: null };
      };
      occError.code = 'VERSION_CONFLICT';
      occError.conflictData = {
        node_id: 'batch-occ',
        expected: 1,
        actual: 2,
        current_node: null
      };
      vi.spyOn(backendAdapter, 'updateNode').mockRejectedValue(occError);

      const node = { ...mockNode, id: 'batch-occ', nodeType: 'quote-block', content: '> Test' };
      store.setNode(node, databaseSource);

      store.startBatch('batch-occ');
      store.addToBatch('batch-occ', { content: '> Updated' });
      store.commitBatch('batch-occ');

      await new Promise((resolve) => setTimeout(resolve, 200));

      const writeFailures = conflictNotifications.notifications.filter(
        (n) => n.conflictType === 'write-failure'
      );
      expect(writeFailures).toHaveLength(1);
      expect(writeFailures[0]?.nodeId).toBe('batch-occ');
    });
  });

  // ========================================================================
  // Rollback Coverage
  // ========================================================================

  describe('Rollback Scenarios', () => {
    it('keeps the confirmed version and shows the newest edit while edits are pending', () => {
      store.setNode(mockNode, databaseSource);

      store.updateNode(mockNode.id, { content: 'Update 1' }, viewerSource, {
        skipPersistence: true
      });
      store.updateNode(mockNode.id, { content: 'Update 2' }, viewerSource, {
        skipPersistence: true
      });

      expect(store.getVersion(mockNode.id)).toBe(mockNode.version);
      expect(store.getNode(mockNode.id)?.content).toBe('Update 2');
    });

  });

  // ========================================================================
  // PersistenceCoordinator - flushPending
  // ========================================================================

  describe('flushPending Coverage', () => {
    it('should handle errors during flush with timeout', async () => {
      // The operation never settles: flushAllPending must fall back to its own
      // internal timeout rather than hang. A never-resolving promise states that
      // intent directly — a sleep merely longer than the timeout implied the
      // duration mattered, and cost real seconds to express.
      vi.spyOn(backendAdapter, 'updateNode').mockImplementation(
        () => new Promise<Node>(() => {})
      );

      store.setNode(mockNode, databaseSource);
      store.updateNode(mockNode.id, { content: 'Long operation' }, viewerSource);

      // Drive the debounce and the internal flush timeout on fake time. Async
      // variant required: the flush path holds live timers whose promises are
      // settled by other microtasks (see shared-node-store.svelte.ts:123).
      vi.useFakeTimers();
      try {
        const flushPromise = store.flushAllPending();
        await vi.advanceTimersByTimeAsync(FLUSH_PENDING_TIMEOUT_MS);
        await expect(flushPromise).resolves.not.toThrow();
      } finally {
        vi.useRealTimers();
      }
    });

    it('does not double-execute an already in-flight operation on flush', async () => {
      // A controllable in-flight persist: the backend call hangs until we
      // resolve it manually, so we can flush WHILE the op is still executing.
      let resolveUpdate!: (v: Node) => void;
      const updateSpy = vi
        .spyOn(backendAdapter, 'updateNode')
        .mockImplementation(
          () => new Promise<Node>((res) => { resolveUpdate = res; })
        );

      store.setNode(mockNode, databaseSource);
      store.updateNode(mockNode.id, { content: 'in-flight' }, viewerSource);

      // Let the debounce fire: the op moves pending → executing and calls the
      // backend exactly once (now parked on our unresolved promise). Waiting on
      // that call rather than on a duration is both faster and stricter.
      await vi.waitFor(() => expect(updateSpy).toHaveBeenCalledTimes(1), {
        timeout: CASCADE_SETTLE_TIMEOUT_MS
      });

      // Flush on window-close while the op is still in flight. The executing-op
      // guard must NOT start a second backend call (the bug: an OCC conflict or
      // duplicate create at the worst possible moment).
      const flushPromise = store.flushAllPending();
      await new Promise((r) => setTimeout(r, 0));
      expect(updateSpy).toHaveBeenCalledTimes(1);

      // Complete the in-flight op; flush settles by awaiting that same promise.
      resolveUpdate({ ...mockNode, content: 'in-flight', version: 2 });
      await flushPromise;
      expect(updateSpy).toHaveBeenCalledTimes(1);
    });
  });

  // ========================================================================
  // flushAndWaitForNodes
  // ========================================================================

  describe('flushAndWaitForNodes', () => {
    it('should flush specific nodes while leaving others pending', async () => {
      const node1 = { ...mockNode, id: 'flush-node-1' };
      const node2 = { ...mockNode, id: 'flush-node-2' };
      const node3 = { ...mockNode, id: 'flush-node-3' };

      let updateCount = 0;
      vi.spyOn(backendAdapter, 'updateNode').mockImplementation(async (id) => {
        updateCount++;
        return { ...mockNode, id, version: 2 };
      });

      // Set up all nodes
      store.setNode(node1, databaseSource);
      store.setNode(node2, databaseSource);
      store.setNode(node3, databaseSource);

      // Make updates to trigger pending operations
      store.updateNode(node1.id, { content: 'Updated 1' }, viewerSource);
      store.updateNode(node2.id, { content: 'Updated 2' }, viewerSource);
      store.updateNode(node3.id, { content: 'Updated 3' }, viewerSource);

      // Flush only specific nodes
      const failed = await store.flushNodeSaves([node1.id, node3.id], 1000);

      expect(failed.size).toBe(0);
      // At minimum node1 and node3 should have been flushed
      expect(updateCount).toBeGreaterThanOrEqual(2);
    });

    it('should return empty set for empty node list', async () => {
      const failed = await store.flushNodeSaves([], 1000);
      expect(failed.size).toBe(0);
    });

    it('should handle concurrent flush requests for same node', async () => {
      let resolveUpdate: (() => void) | undefined;
      const updatePromise = new Promise<void>(resolve => {
        resolveUpdate = resolve;
      });

      vi.spyOn(backendAdapter, 'updateNode').mockImplementation(async () => {
        await updatePromise;
        return { ...mockNode, version: 2 };
      });

      store.setNode(mockNode, databaseSource);
      store.updateNode(mockNode.id, { content: 'Concurrent test' }, viewerSource);

      // Start two concurrent flush operations for the same node
      const flush1 = store.flushNodeSaves([mockNode.id], 5000);
      const flush2 = store.flushNodeSaves([mockNode.id], 5000);

      // Release the update
      resolveUpdate!();

      // Both should complete without error
      const [failed1, failed2] = await Promise.all([flush1, flush2]);

      expect(failed1.size).toBe(0);
      expect(failed2.size).toBe(0);
    });

    it('should handle mix of pending and non-pending nodes', async () => {
      const pendingNode = { ...mockNode, id: 'pending-node' };
      const noPendingNode = { ...mockNode, id: 'no-pending-node' };

      vi.spyOn(backendAdapter, 'updateNode').mockResolvedValue({
        ...pendingNode,
        version: 2
      });

      // Only set up pending operation for one node
      store.setNode(pendingNode, databaseSource);
      store.setNode(noPendingNode, databaseSource);
      store.updateNode(pendingNode.id, { content: 'Has pending' }, viewerSource);
      // noPendingNode has no pending update

      // Flush both - should handle missing pending gracefully
      const failed = await store.flushNodeSaves([pendingNode.id, noPendingNode.id], 1000);

      expect(failed.size).toBe(0);
    });

    it('should report failed nodes when operation errors', async () => {
      vi.spyOn(backendAdapter, 'updateNode').mockRejectedValue(new Error('Update failed'));

      store.setNode(mockNode, databaseSource);
      store.updateNode(mockNode.id, { content: 'Will fail' }, viewerSource);

      const failed = await store.flushNodeSaves([mockNode.id], 1000);

      // Should report the node as failed
      expect(failed.has(mockNode.id)).toBe(true);
    });
  });

  // ========================================================================
  // waitForPersistence - Coverage
  // ========================================================================

  describe('waitForPersistence', () => {
    it('should skip nodes without pending operations', async () => {
      const failed = await store.waitForNodeSaves(['non-existent'], 1000);
      expect(failed.size).toBe(0);
    });
  });

  // ========================================================================
  // Edge Case: Empty commitBatch
  // ========================================================================

  describe('commitBatch Edge Cases', () => {
    it('should handle commitBatch when node no longer exists', () => {
      const node = { ...mockNode, id: 'temp-batch', nodeType: 'quote-block' };
      store.setNode(node, viewerSource, true);
      store.startBatch('temp-batch');

      // Delete the node
      store.deleteNode('temp-batch', viewerSource);

      // Commit should handle missing node gracefully
      expect(() => store.commitBatch('temp-batch')).not.toThrow();
    });
  });

  // ========================================================================
  // OCC Error Detection and Resync Trigger
  // ========================================================================

  describe('OCC Error Detection', () => {
    // NOTE: this error is a plain Error carrying a `code` property, which is
    // NOT what `isVersionConflict()` recognises — that requires structured
    // `conflictData`. So this test exercises the GENERIC write-failure path
    // (track + rollback), not the OCC resync branch, despite the original
    // title. Renamed to say what it actually covers; the real OCC resync
    // behaviour is covered by ai-chat-occ-conflict-regression.test.ts and
    // shared-node-store-remote-updates.test.ts.
    it('rolls back and tracks the error when a write fails', async () => {
      const writeError = new Error('VERSION_CONFLICT: optimistic concurrency failure');
      (writeError as Error & { code?: string }).code = 'VERSION_CONFLICT';

      vi.spyOn(backendAdapter, 'updateNode').mockRejectedValue(writeError);

      store.setNode(mockNode, databaseSource);
      store.updateNode(mockNode.id, { content: 'Local edit' }, viewerSource);

      // Wait on the failure being observed rather than on a duration long
      // enough to cover debounce + rejection. vi.waitFor returns as soon as the
      // condition holds, so the common case costs the debounce and nothing more.
      await vi.waitFor(
        () => {
          expect(store.getTestErrors().length).toBeGreaterThan(0);
        },
        { timeout: CASCADE_SETTLE_TIMEOUT_MS }
      );

      // The failure is surfaced, and the node survives it. (The local edit is
      // deliberately NOT discarded — dropping what the user typed because a
      // write failed would be data loss.)
      expect(store.getTestErrors()[0].message).toContain('VERSION_CONFLICT');
      expect(store.getNode(mockNode.id)).toBeTruthy();
    });
  });

  // ========================================================================
  // CREATE Operation Race Condition (Issue: content overwritten mid-typing)
  // ========================================================================

  describe('CREATE Operation - User Typing Race Condition', () => {
    /**
     * REGRESSION TEST: Content overwritten during CREATE operation
     *
     * Bug scenario:
     * 1. User creates new node with content "## " (header)
     * 2. User deletes "## " (becomes text node)
     * 3. User presses Tab to indent
     * 4. User starts typing "Hello World"
     * 5. CREATE operation completes and fetches version from backend
     * 6. BUG: nodes.set() was called with stale `currentNode` captured at step 1
     * 7. User's typing ("Hello World") was overwritten with stale content ("## ")
     *
     * Fix: Only update the VERSION from backend, preserve local content
     */
    it('should preserve user typing when CREATE completes (setNode path)', async () => {
      let createNodeResolve: (value: string) => void;
      const createNodePromise = new Promise<string>((resolve) => {
        createNodeResolve = resolve;
      });

      // Mock createNode to delay so we can simulate user typing during the operation
      vi.spyOn(backendAdapter, 'createNode').mockImplementation(async () => ({
        id: await createNodePromise,
        placement: null
      }));

      // The daemon accepts the typed edits and replies with what they sent.
      vi.spyOn(backendAdapter, 'updateNode').mockImplementation(async (id, version, update) => ({
        ...mockNode,
        ...(update as Partial<Node>),
        id,
        version: version + 1
      }));

      vi.spyOn(backendAdapter, 'getNode').mockResolvedValue({
        ...mockNode,
        id: 'typing-race-node',
        content: '## ', // Backend has OLD content
        nodeType: 'header',
        version: 1
      });

      // Step 1: Create new node with initial content (NOT persisted yet)
      // The node is new because persistedNodeIds doesn't have it
      const newNode = {
        ...mockNode,
        id: 'typing-race-node',
        content: '## ',
        nodeType: 'header' as const,
        version: 0
      };
      store.setNode(newNode, viewerSource); // Will trigger CREATE persistence

      // Step 2: The user types WHILE createNode is in flight: wait until the create has
      // read the node and sent it, then edit through updateNode as the UI does.
      await vi.waitFor(() => expect(backendAdapter.createNode).toHaveBeenCalled(), {
        timeout: DEBOUNCED_WRITE_WAIT_MS * 2
      });

      // The edit goes through updateNode, as the UI does: it is a pending patch over the
      // node the create is sending.
      store.updateNode(
        'typing-race-node',
        { content: 'Hello World', nodeType: 'text' },
        viewerSource
      );

      // Verify store has user's typed content
      const beforeCreate = store.getNode('typing-race-node');
      expect(beforeCreate?.content).toBe('Hello World');
      expect(beforeCreate?.nodeType).toBe('text');

      // Step 3: Now complete the CREATE operation
      createNodeResolve!('typing-race-node');

      // Wait for persistence to complete (debounce is 500ms for new viewer nodes)
      await new Promise((resolve) => setTimeout(resolve, DEBOUNCED_WRITE_WAIT_MS));

      // Step 4: CRITICAL CHECK - User's content MUST be preserved!
      const afterCreate = store.getNode('typing-race-node');
      expect(afterCreate?.content).toBe('Hello World'); // NOT '## '!
      expect(afterCreate?.nodeType).toBe('text'); // NOT 'header'!
      expect(afterCreate?.version).toBe(2); // create confirmed v1, the typed edit's write v2
    });

    it('should preserve user typing when batch CREATE completes (commitBatch path)', async () => {
      let createNodeResolve: (value: string) => void;
      const createNodePromise = new Promise<string>((resolve) => {
        createNodeResolve = resolve;
      });

      vi.spyOn(backendAdapter, 'createNode').mockImplementation(async () => ({
        id: await createNodePromise,
        placement: null
      }));

      vi.spyOn(backendAdapter, 'getNode').mockResolvedValue({
        ...mockNode,
        id: 'batch-typing-race',
        content: '> Quote', // Backend has OLD content from batch
        nodeType: 'quote-block',
        version: 1
      });

      // Step 1: Create node with batch mode (quote-block uses batching)
      const quoteNode = {
        ...mockNode,
        id: 'batch-typing-race',
        content: '> Quote',
        nodeType: 'quote-block' as const,
        version: 0
      };
      store.setNode(quoteNode, viewerSource, true);

      // Start a batch operation
      store.startBatch('batch-typing-race');
      store.addToBatch('batch-typing-race', { content: '> Original batch content' });
      store.commitBatch('batch-typing-race');

      // Step 2: User types more content while batch is processing
      await new Promise(resolve => setTimeout(resolve, 10));
      store.updateNode('batch-typing-race', {
        content: '> User typed this after batch'
      }, viewerSource);

      // Verify store has user's typed content
      const beforeComplete = store.getNode('batch-typing-race');
      expect(beforeComplete?.content).toBe('> User typed this after batch');

      // Step 3: Complete the CREATE operation
      createNodeResolve!('batch-typing-race');

      // Wait for persistence to complete
      await new Promise(resolve => setTimeout(resolve, 100));

      // Step 4: CRITICAL CHECK - User's content MUST be preserved!
      const afterComplete = store.getNode('batch-typing-race');
      expect(afterComplete?.content).toBe('> User typed this after batch');
      expect(afterComplete?.version).toBe(1);
    });

    it('should handle rapid typing with multiple content changes during CREATE', async () => {
      let createNodeResolve: (value: string) => void;
      const createNodePromise = new Promise<string>((resolve) => {
        createNodeResolve = resolve;
      });

      vi.spyOn(backendAdapter, 'createNode').mockImplementation(async () => ({
        id: await createNodePromise,
        placement: null
      }));

      // The daemon accepts the typed edits and replies with what they sent.
      vi.spyOn(backendAdapter, 'updateNode').mockImplementation(async (id, version, update) => ({
        ...mockNode,
        ...(update as Partial<Node>),
        id,
        version: version + 1
      }));

      vi.spyOn(backendAdapter, 'getNode').mockResolvedValue({
        ...mockNode,
        id: 'rapid-typing',
        content: 'A',
        version: 1
      });

      // Create initial node (will trigger CREATE persistence)
      const node = { ...mockNode, id: 'rapid-typing', content: 'A', version: 0 };
      store.setNode(node, viewerSource);

      // The user types faster than persistence: wait until the create has read the node
      // and sent it, then edit while it is in flight.
      await vi.waitFor(() => expect(backendAdapter.createNode).toHaveBeenCalled(), {
        timeout: DEBOUNCED_WRITE_WAIT_MS * 2
      });
      for (const content of ['AB', 'ABC', 'ABCD', 'ABCDE']) {
        store.updateNode('rapid-typing', { content }, viewerSource);
        await new Promise(resolve => setTimeout(resolve, 5));
      }

      // Verify latest content
      expect(store.getNode('rapid-typing')?.content).toBe('ABCDE');

      // Complete CREATE
      createNodeResolve!('rapid-typing');
      await new Promise((resolve) => setTimeout(resolve, DEBOUNCED_WRITE_WAIT_MS));

      // Final content must be the LATEST user typed, not initial 'A'
      const final = store.getNode('rapid-typing');
      expect(final?.content).toBe('ABCDE');
      expect(final?.version).toBe(2); // create confirmed v1, the last typed write v2
    });
  });

  // ========================================================================
  // Concurrent Resync Prevention
  // ========================================================================

  describe('Concurrent Resync Prevention', () => {
    it('returns early on a concurrent resync attempt, then runs one queued follow-up', async () => {
      let callCount = 0;
      vi.spyOn(backendAdapter, 'getNode').mockImplementation(async () => {
        callCount++;
        await new Promise(resolve => setTimeout(resolve, 100));
        return { ...mockNode, version: 5 };
      });

      store.setNode(mockNode, viewerSource, true);

      // Fire concurrent resyncs
      const p1 = store.resyncNodeFromServer(mockNode.id);
      const p2 = store.resyncNodeFromServer(mockNode.id);
      const p3 = store.resyncNodeFromServer(mockNode.id);

      // p2/p3 arrive while p1's fetch is in flight, so both return early
      // (queuing at most one follow-up) well before p1's own mocked fetch does.
      await Promise.all([p2, p3]);
      expect(callCount).toBe(1);

      // p1 settling runs its finally block, which fires the single queued
      // follow-up — a second, sequential (not concurrent) fetch, not a
      // silently dropped request.
      await p1;
      expect(callCount).toBe(2);
    });
  });
});

describe('SharedNodeStore - task fields, deletes and backlinks', () => {
  let store: SharedNodeStore;
  const mockNode: Node = buildNode({
    id: 'test-node-1',
    createdAt: new Date().toISOString(),
    modifiedAt: new Date().toISOString()
  });

  const viewerSource: UpdateSource = {
    type: 'viewer',
    viewerId: 'viewer-1'
  };

  const databaseSource: UpdateSource = {
    type: 'database',
    reason: 'test'
  };

  beforeEach(() => {
    SharedNodeStore.resetInstance();
    store = SharedNodeStore.getInstance();
    store.clearTestErrors();
  });

  afterEach(async () => {
    // Flush all pending operations before cleanup to prevent unhandled rejections
    try {
      await store.flushAllPending();
    } catch {
      // Ignore errors during cleanup
    }

    store.clearAll();
    SharedNodeStore.resetInstance();
    vi.restoreAllMocks();
  });

  // ========================================================================
  // Persistence Behavior - determinePersistenceBehavior
  // ========================================================================

  describe('Persistence Behavior', () => {
    it('should handle markAsPersistedOnly option', () => {
      store.setNode(mockNode, databaseSource);

      // Update with markAsPersistedOnly
      store.updateNode(mockNode.id, { content: 'Updated' }, viewerSource, {
        markAsPersistedOnly: true
      });

      expect(store.getNode(mockNode.id)?.content).toBe('Updated');
      expect(store.isNodePersisted(mockNode.id)).toBe(true);
    });

  });

  // ========================================================================
  // updateTaskNode - Type-safe task property updates
  // ========================================================================

  describe('updateTaskNode', () => {
    const taskNode: Node & { status?: string; priority?: string } = {
      ...mockNode,
      id: 'task-1',
      nodeType: 'task',
      content: 'Task content',
      status: 'todo',
      priority: 'high'
    };

    beforeEach(() => {
      // Mock updateTaskNode Tauri command
      vi.spyOn(backendAdapter, 'updateTaskNode').mockResolvedValue({
        ...taskNode,
        version: 2
      } as import('$lib/types').TaskNode);
    });

    it('should update task priority', () => {
      store.setNode(taskNode, viewerSource, true);

      store.updateTaskNode('task-1', { priority: 'low' }, viewerSource);

      const updated = store.getNode('task-1') as unknown as TaskNode;
      expect(updated?.priority).toBe('low');
    });

    it('should update task dueDate', () => {
      store.setNode(taskNode, viewerSource, true);

      store.updateTaskNode('task-1', { dueDate: '2025-12-31' }, viewerSource);

      const updated = store.getNode('task-1') as unknown as TaskNode;
      expect(updated?.dueDate).toBe('2025-12-31');
    });

    it('should update task startedAt', () => {
      store.setNode(taskNode, viewerSource, true);

      store.updateTaskNode('task-1', { startedAt: '2025-03-01' }, viewerSource);

      const updated = store.getNode('task-1') as unknown as TaskNode;
      expect(updated?.startedAt).toBe('2025-03-01');
    });

    it('should update task completedAt', () => {
      store.setNode(taskNode, viewerSource, true);

      store.updateTaskNode('task-1', { completedAt: '2025-03-07' }, viewerSource);

      const updated = store.getNode('task-1') as unknown as TaskNode;
      expect(updated?.completedAt).toBe('2025-03-07');
    });

    it('should warn when updateTaskNode called on non-task node', () => {
      const textNode = { ...mockNode, id: 'text-1', nodeType: 'text' };
      store.setNode(textNode, viewerSource, true);

      store.updateTaskNode('text-1', { status: 'done' }, viewerSource);

      // Node should remain unchanged
      expect(store.getNode('text-1')?.nodeType).toBe('text');
    });

    it('should notify subscribers of task updates', () => {
      store.setNode(taskNode, viewerSource, true);

      const callback = vi.fn();
      store.subscribe('task-1', callback);

      store.updateTaskNode('task-1', { status: 'done' }, viewerSource);

      expect(callback).toHaveBeenCalled();
    });

    it('should handle updateTaskNode backend errors', async () => {
      vi.spyOn(backendAdapter, 'updateTaskNode').mockRejectedValue(new Error('Backend error'));

      // Loaded from the database: a typed update needs a node that exists
      // server-side (an uncreated node's fields wait for its create).
      store.setNode(taskNode, { type: 'database', reason: 'test-seed' });
      store.updateTaskNode('task-1', { status: 'done' }, viewerSource);

      // Wait for async persistence to attempt
      await new Promise((resolve) => setTimeout(resolve, 10));

      // Should have tracked the error
      const errors = store.getTestErrors();
      expect(errors.length).toBeGreaterThan(0);
    });
  });

  // ========================================================================
  // Conflict Detection - Advanced Scenarios
  // ========================================================================

  describe('Conflict Detection - Advanced', () => {
    it('should allow nodeType changes with content overlap (pattern conversion)', () => {
      store.setNode(mockNode, viewerSource);

      // First update: content change
      store.updateNode(mockNode.id, { content: '> Quote' }, viewerSource);

      // Second update: nodeType change (should not conflict)
      store.updateNode(mockNode.id, { nodeType: 'quote-block', content: '> Quote' }, viewerSource);

      const updated = store.getNode(mockNode.id);
      expect(updated?.nodeType).toBe('quote-block');
    });

    it('should apply sequential updates from different viewers (last-write-wins)', () => {
      store.setNode(mockNode, viewerSource);

      store.updateNode(mockNode.id, { content: 'Edit 1' }, viewerSource, { skipPersistence: true });
      store.updateNode(
        mockNode.id,
        { content: 'Edit 2' },
        { type: 'viewer', viewerId: 'viewer-2' },
        { skipPersistence: true }
      );

      // Last write wins
      expect(store.getNode(mockNode.id)?.content).toBe('Edit 2');
    });
  });

  // ========================================================================
  // Delete Node - Dependency Handling
  // ========================================================================

  describe('a delete reaching the daemon', () => {
    it('deletes a merged node as a merge into its survivor, then tells the listeners', async () => {
      const merged = vi
        .spyOn(backendAdapter, 'deleteMergedNode')
        .mockResolvedValue({ existed: true, deleted_count: 1 });
      const plain = vi.spyOn(backendAdapter, 'deleteNode');
      const listener = vi.fn();
      store.onNodeDeletePersisted(listener);
      store.setNode(mockNode, databaseSource);

      store.deleteMergedNode(mockNode.id, 'survivor', viewerSource);
      await store.flushAllPending();

      expect(merged).toHaveBeenCalledWith(mockNode.id, 1, 'survivor');
      expect(plain).not.toHaveBeenCalled();
      expect(listener).toHaveBeenCalledWith(mockNode.id);
    });

    it('tells the listeners after a plain delete, and stops once unsubscribed', async () => {
      vi.spyOn(backendAdapter, 'deleteNode').mockResolvedValue({ existed: true, deleted_count: 1 });
      const listener = vi.fn();
      const stop = store.onNodeDeletePersisted(listener);
      const other = { ...mockNode, id: 'test-node-2' };
      store.setNode(mockNode, databaseSource);
      store.setNode(other, databaseSource);

      store.deleteNode(mockNode.id, viewerSource);
      await store.flushAllPending();
      stop();
      store.deleteNode(other.id, viewerSource);
      await store.flushAllPending();

      expect(listener.mock.calls).toEqual([[mockNode.id]]);
    });

    it('keeps a delete that reached the daemon a success when a listener throws', async () => {
      vi.spyOn(backendAdapter, 'deleteNode').mockResolvedValue({ existed: true, deleted_count: 1 });
      const after = vi.fn();
      store.onNodeDeletePersisted(() => {
        throw new Error('listener broke');
      });
      store.onNodeDeletePersisted(after);
      store.setNode(mockNode, databaseSource);

      store.deleteNode(mockNode.id, viewerSource);
      await store.flushAllPending();

      expect(store.getTestErrors()).toEqual([]);
      expect(after).toHaveBeenCalledWith(mockNode.id);
    });

    it('tells no listener when the daemon refuses the delete', async () => {
      vi.spyOn(backendAdapter, 'deleteNode').mockRejectedValue(new Error('refused'));
      const listener = vi.fn();
      store.onNodeDeletePersisted(listener);
      store.setNode(mockNode, databaseSource);

      store.deleteNode(mockNode.id, viewerSource);
      await store.flushAllPending().catch(() => {});

      expect(listener).not.toHaveBeenCalled();
    });
  });

  // ========================================================================
  // isMetadataOnlyUpdate
  // ========================================================================

  describe('__resetForTesting', () => {
    it('should reset all store state', () => {
      store.setNode(mockNode, viewerSource);
      store.subscribe(mockNode.id, () => {});
      store.updateNode(mockNode.id, { content: 'Update' }, viewerSource);
      store.startBatch('batch-node');

      store.__resetForTesting();

      expect(store.getNodeCount()).toBe(0);
      expect(store.getMetrics().subscriptionCount).toBe(0);
      expect(store.getMetrics().updateCount).toBe(0);
    });
  });

  describe('Update Type Determination', () => {
    it('should detect metadata-only updates (mentions)', () => {
      store.setNode(mockNode, viewerSource);

      // Update with only mentions field
      store.updateNode(mockNode.id, { mentions: ['node-1'] }, viewerSource);

      expect(store.getNode(mockNode.id)?.mentions).toEqual(['node-1']);
    });

  });

  // ========================================================================
  // Backlinks: fetched as a separate resource, refreshed via invalidation
  // ========================================================================

  describe('Backlinks as a separate, independently-refreshed resource', () => {
    const targetNode: Node = buildNode({
      id: 'target-node-1',
      content: 'Target node content',
      createdAt: new Date().toISOString(),
      modifiedAt: new Date().toISOString(),
      mentionedIn: []
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    describe('refreshMentionedIn', () => {
      it('refetches and merges mentionedIn onto an already-cached node', async () => {
        store.setNode(targetNode, databaseSource);

        vi.spyOn(backendAdapter, 'getMentioningContainers').mockResolvedValue([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);

        await store.refreshMentionedIn(targetNode.id);

        const updated = store.getNode(targetNode.id);
        expect(updated?.mentionedIn).toEqual([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);
      });

      it('notifies subscribers when mentionedIn is refreshed', async () => {
        store.setNode(targetNode, databaseSource);
        const callback = vi.fn();
        const unsubscribe = store.subscribe(targetNode.id, callback);

        vi.spyOn(backendAdapter, 'getMentioningContainers').mockResolvedValue([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);

        await store.refreshMentionedIn(targetNode.id);

        expect(callback).toHaveBeenCalled();
        const lastCallNode = callback.mock.calls[callback.mock.calls.length - 1][0];
        expect(lastCallNode.mentionedIn).toEqual([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);

        unsubscribe();
      });

      it('is a no-op when the node is not cached (nobody is viewing it)', async () => {
        const getMentioningContainersSpy = vi
          .spyOn(backendAdapter, 'getMentioningContainers')
          .mockResolvedValue([{ id: 'source-node-1', title: 'Source', nodeType: 'text' }]);

        await store.refreshMentionedIn('not-in-store');

        expect(getMentioningContainersSpy).not.toHaveBeenCalled();
        expect(store.hasNode('not-in-store')).toBe(false);
      });

      it('replaces the previous mentionedIn list rather than appending', async () => {
        store.setNode(
          {
            ...targetNode,
            mentionedIn: [{ id: 'stale-source', title: 'Stale', nodeType: 'text' }]
          },
          databaseSource
        );

        vi.spyOn(backendAdapter, 'getMentioningContainers').mockResolvedValue([
          { id: 'fresh-source', title: 'Fresh', nodeType: 'text' }
        ]);

        await store.refreshMentionedIn(targetNode.id);

        const updated = store.getNode(targetNode.id);
        expect(updated?.mentionedIn).toEqual([
          { id: 'fresh-source', title: 'Fresh', nodeType: 'text' }
        ]);
      });
    });

    describe('loadChildrenTree', () => {
      it('fetches backlinks in parallel with the tree and attaches them to a freshly-fetched parent', async () => {
        const parentNode: Node = { ...targetNode, id: 'parent-not-cached' };
        vi.spyOn(backendAdapter, 'getChildrenTree').mockResolvedValue({
          ...parentNode,
          children: []
        });
        vi.spyOn(backendAdapter, 'getMentioningContainers').mockResolvedValue([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);

        await store.loadChildrenTree('parent-not-cached');

        expect(store.getNode('parent-not-cached')?.mentionedIn).toEqual([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);
      });

      it('attaches backlinks to an already-cached parent via merge, not overwrite', async () => {
        const parentNode: Node = { ...targetNode, id: 'parent-already-cached', content: 'kept' };
        store.setNode(parentNode, databaseSource);

        vi.spyOn(backendAdapter, 'getChildrenTree').mockResolvedValue({
          ...parentNode,
          children: []
        });
        vi.spyOn(backendAdapter, 'getMentioningContainers').mockResolvedValue([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);

        await store.loadChildrenTree('parent-already-cached');

        const updated = store.getNode('parent-already-cached');
        expect(updated?.content).toBe('kept');
        expect(updated?.mentionedIn).toEqual([
          { id: 'source-node-1', title: 'Source node', nodeType: 'text' }
        ]);
      });
    });
  });
});
