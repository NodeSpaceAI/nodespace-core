/**
 * Backend Adapter Tests
 *
 * Comprehensive test suite for the backend adapter module that provides
 * the frontend's backend door across Tauri (IPC) and mock (test) environments.
 *
 * Tests cover:
 * - TauriAdapter (IPC communication) - via mocked Tauri environment
 * - MockAdapter (test environment) - via NODE_ENV=test
 * - Environment detection functions
 * - Error handling and edge cases
 */

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import type { Node, TaskNode, TaskNodeUpdate, NodeWithChildren } from '$lib/types';
import type {
  CreateNodeInput,
  UpdateNodeInput,
  DeleteResult,
  NodeQuery,
  CreateContainerInput
} from '$lib/services/backend-adapter';
import type { SchemaNode } from '$lib/types/schema-node';

describe('Backend Adapter - MockAdapter (Test Environment)', () => {
  let originalEnv: string | undefined;

  beforeEach(() => {
    originalEnv = process.env.NODE_ENV;
    vi.stubEnv('NODE_ENV', 'test');
    vi.resetModules();
  });

  afterEach(() => {
    if (originalEnv) {
      vi.stubEnv('NODE_ENV', originalEnv);
    }
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  describe('Node CRUD Operations', () => {
    it('should return mock ID from createNode', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const input: CreateNodeInput = {
        id: 'test-id',
        nodeType: 'text',
        content: 'Test content'
      };

      const result = await adapter.createNode(input);

      expect(result).toEqual({ id: 'mock-id', placement: null });
    });

    it('should return null from getNode', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getNode('any-id');

      expect(result).toBeNull();
    });

    it('should return empty node object from updateNode', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();
      const update: UpdateNodeInput = { content: 'Updated' };

      const result = await adapter.updateNode('node-1', 1, update);

      expect(result).toBeDefined();
      expect(typeof result).toBe('object');
    });

    it('should return empty task node from updateTaskNode', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();
      const update: TaskNodeUpdate = { status: 'done' };

      const result = await adapter.updateTaskNode('task-1', 1, update);

      expect(result).toBeDefined();
      expect(typeof result).toBe('object');
    });

    it('should return delete result with correct ID', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.deleteNode('delete-me', 1);

      expect(result).toEqual({
        existed: true,
        deleted_count: 0
      });
    });
  });

  describe('Hierarchy Operations', () => {
    it('should return empty array from getChildren', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getChildren('parent-id');

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });

    it('should return empty array from getDescendants', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getDescendants('root-id');

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });

    it('should return tree structure from getChildrenTree with valid parent', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getChildrenTree('parent-id');

      expect(result).not.toBeNull();
      expect(result).toHaveProperty('id', 'parent-id');
      expect(result).toHaveProperty('children');
      expect(Array.isArray(result?.children)).toBe(true);
    });

    it('should return null from getChildrenTree with non-existent parent', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getChildrenTree('non-existent');

      expect(result).toBeNull();
    });

    it('should return null from getParent', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      expect(await adapter.getParent('node-id')).toBeNull();
    });

    it('should handle moveNode and return updated node', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      // moveNode now returns the updated Node with new version
      const result = await adapter.moveNode('node-1', 1, 'new-parent', null);
      expect(result).toBeDefined();
    });
  });

  describe('Mention Operations', () => {
    it('should handle createMention without error', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      await expect(
        adapter.createMention('source', 'target')
      ).resolves.toBeUndefined();
    });

    it('should handle deleteMention without error', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      await expect(
        adapter.deleteMention('source', 'target')
      ).resolves.toBeUndefined();
    });

    it('should return empty array from getOutgoingMentions', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getOutgoingMentions('node-id');

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });

    it('should return empty array from getIncomingMentions', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getIncomingMentions('node-id');

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });

    it('should return empty array from getMentioningContainers', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getMentioningContainers('node-id');

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });
  });

  describe('Query Operations', () => {
    it('should return empty array from queryNodes', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();
      const query: NodeQuery = { contentContains: 'test' };

      const result = await adapter.queryNodes(query);

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });

    it('should return empty array from mentionAutocomplete', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.mentionAutocomplete('search', 10);

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });
  });

  describe('Composite Operations', () => {
    it('should return mock container ID from createContainerNode', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();
      const input: CreateContainerInput = {
        content: 'Container',
        nodeType: 'text'
      };

      const result = await adapter.createContainerNode(input);

      expect(result).toBe('mock-container-id');
    });
  });

  describe('Schema Operations', () => {
    it('should return empty array from getAllSchemas', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getAllSchemas();

      expect(Array.isArray(result)).toBe(true);
      expect(result).toHaveLength(0);
    });

    it('should return mock schema from getSchema', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const result = await adapter.getSchema('test-schema');

      expect(result).toBeDefined();
      expect(result.id).toBe('test-schema');
      expect(result.nodeType).toBe('schema');
      expect(result.isCore).toBe(false);
      expect(result.schemaVersion).toBe(1);
      expect(Array.isArray(result.fields)).toBe(true);
    });
  });
});

describe('Backend Adapter - TauriAdapter (Tauri IPC Mode)', () => {
  let mockInvoke: ReturnType<typeof vi.fn>;
  let originalEnv: string | undefined;

  beforeEach(async () => {
    originalEnv = process.env.NODE_ENV;

    // Not in test mode -> allows TauriAdapter selection
    vi.stubEnv('NODE_ENV', 'development');

    // Set up Tauri environment
    (globalThis.window as Window & { __TAURI__?: unknown }).__TAURI__ = {};

    mockInvoke = vi.fn();

    // Mock the Tauri core module BEFORE importing backend-adapter
    vi.doMock('@tauri-apps/api/core', () => ({
      invoke: mockInvoke
    }));

    vi.resetModules();
  });

  afterEach(() => {
    delete (globalThis.window as Window & { __TAURI__?: unknown }).__TAURI__;
    delete (globalThis.window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;

    if (originalEnv) {
      vi.stubEnv('NODE_ENV', originalEnv);
    }
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
    vi.resetModules();
  });

  describe('Node CRUD Operations', () => {
    it('should create node via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce({ id: 'created-node-id', placement: null });

      const input: CreateNodeInput = {
        id: 'test-id',
        nodeType: 'text',
        content: 'Test content',
        properties: { key: 'value' },
        mentions: ['mention-1'],
        parentId: 'parent-1',
        insertPosition: { type: 'after', siblingId: 'sibling-1' }
      };

      const result = await adapter.createNode(input);

      expect(result).toEqual({ id: 'created-node-id', placement: null });
      expect(mockInvoke).toHaveBeenCalledWith('create_node', {
        node: {
          id: 'test-id',
          nodeType: 'text',
          content: 'Test content',
          properties: { key: 'value' },
          mentions: ['mention-1'],
          parentId: 'parent-1',
          insertPosition: { type: 'after', siblingId: 'sibling-1' },
          compareSkills: false
        }
      });
    });

    it('should handle createNode with default values', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce({ id: 'node-id', placement: null });

      const input: CreateNodeInput = {
        id: 'test-id',
        nodeType: 'text',
        content: 'Test'
      };

      await adapter.createNode(input);

      expect(mockInvoke).toHaveBeenCalledWith('create_node', {
        node: expect.objectContaining({
          properties: {},
          mentions: [],
          parentId: null,
          insertPosition: null
        })
      });
    });

    it('should get node via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockNode: Node = {
        lifecycleStatus: 'active',
        id: 'node-1',
        nodeType: 'text',
        content: 'Content',
        version: 1,
        createdAt: '2025-01-01T00:00:00Z',
        modifiedAt: '2025-01-01T00:00:00Z',
        properties: {}
      };

      mockInvoke.mockResolvedValueOnce(mockNode);

      const result = await adapter.getNode('node-1');

      expect(result).toEqual(mockNode);
      expect(mockInvoke).toHaveBeenCalledWith('get_node', { id: 'node-1' });
    });

    it('should update node via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockNode: Node = {
        lifecycleStatus: 'active',
        id: 'node-1',
        nodeType: 'text',
        content: 'Updated',
        version: 2,
        createdAt: '2025-01-01T00:00:00Z',
        modifiedAt: '2025-01-02T00:00:00Z',
        properties: {}
      };

      mockInvoke.mockResolvedValueOnce({ node: mockNode, skillComparison: null });

      const update: UpdateNodeInput = { content: 'Updated' };
      const result = await adapter.updateNode('node-1', 1, update);

      expect(result).toEqual(mockNode);
      expect(mockInvoke).toHaveBeenCalledWith('update_node', {
        id: 'node-1',
        version: 1,
        update,
        compareSkills: false
      });
    });

    it('asks for the closest skills on an update comparing skills, and returns them', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const saved = {
        node: { id: 'skill-1', nodeType: 'skill', content: 'Renamed', version: 2 },
        skillComparison: { closest: [], unavailable: 'the embedding model is not loaded' }
      };
      mockInvoke.mockResolvedValueOnce(saved);

      const update: UpdateNodeInput = { content: 'Renamed' };
      const result = await adapter.updateNodeComparingSkills('skill-1', 1, update);

      expect(result).toEqual(saved);
      expect(mockInvoke).toHaveBeenCalledWith('update_node', {
        id: 'skill-1',
        version: 1,
        update,
        compareSkills: true
      });
    });

    it('passes compareSkills to the typed skill update and returns the comparison', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const saved = {
        node: { id: 'skill-1', nodeType: 'skill', content: 'Skill', version: 2 },
        skillComparison: {
          closest: [
            { id: 'skill-2', name: 'Other', similarity: 0.8, useFor: 'Other work', notFor: null }
          ],
          unavailable: null
        }
      };
      mockInvoke.mockResolvedValueOnce(saved);

      const result = await adapter.updateSkillNode('skill-1', 1, { useFor: 'Work' }, true);

      expect(result).toEqual(saved);
      expect(mockInvoke).toHaveBeenCalledWith('update_skill_node', {
        id: 'skill-1',
        version: 1,
        update: { useFor: 'Work' },
        compareSkills: true
      });
    });

    it('should update task node via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockTaskNode: TaskNode = {
        lifecycleStatus: 'active',
        properties: {},
        id: 'task-1',
        nodeType: 'task',
        content: 'Task',
        version: 2,
        createdAt: '2025-01-01T00:00:00Z',
        modifiedAt: '2025-01-02T00:00:00Z',
        status: 'done',
        priority: 'high'
      };

      mockInvoke.mockResolvedValueOnce(mockTaskNode);

      const update: TaskNodeUpdate = { status: 'done' };
      const result = await adapter.updateTaskNode('task-1', 1, update);

      expect(result).toEqual(mockTaskNode);
      expect(mockInvoke).toHaveBeenCalledWith('update_task_node', {
        id: 'task-1',
        version: 1,
        update
      });
    });

    it('should delete node via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockResult: DeleteResult = {
        existed: true,
        deleted_count: 5
      };

      mockInvoke.mockResolvedValueOnce(mockResult);

      const result = await adapter.deleteNode('node-1', 1);

      expect(result).toEqual(mockResult);
      expect(mockInvoke).toHaveBeenCalledWith('delete_node', {
        id: 'node-1',
        version: 1
      });
    });
  });

  describe('Hierarchy Operations', () => {
    it('should get children via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockChildren: Node[] = [
        { lifecycleStatus: 'active', id: 'child-1', nodeType: 'text', content: 'Child', version: 1, createdAt: '2025-01-01T00:00:00Z', modifiedAt: '2025-01-01T00:00:00Z', properties: {} }
      ];

      mockInvoke.mockResolvedValueOnce(mockChildren);

      const result = await adapter.getChildren('parent-1');

      expect(result).toEqual(mockChildren);
      expect(mockInvoke).toHaveBeenCalledWith('get_children', { parentId: 'parent-1' });
    });

    it('should get descendants via a single get_children_tree call', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockTree: NodeWithChildren = {
        id: 'root-1',
        nodeType: 'text',
        content: 'Root',
        version: 1,
        createdAt: '2025-01-01T00:00:00Z',
        modifiedAt: '2025-01-01T00:00:00Z',
        properties: {},
        children: [
          {
            id: 'child-1',
            siblingOrder: 1,
            nodeType: 'text',
            content: 'Child 1',
            version: 1,
            createdAt: '2025-01-01T00:00:00Z',
            modifiedAt: '2025-01-01T00:00:00Z',
            properties: {},
            children: [
              {
                id: 'grandchild-1',
                siblingOrder: 1,
                nodeType: 'text',
                content: 'Grandchild',
                version: 1,
                createdAt: '2025-01-01T00:00:00Z',
                modifiedAt: '2025-01-01T00:00:00Z',
                properties: {},
                children: []
              }
            ]
          },
          {
            id: 'child-2',
            siblingOrder: 2,
            nodeType: 'text',
            content: 'Child 2',
            version: 1,
            createdAt: '2025-01-01T00:00:00Z',
            modifiedAt: '2025-01-01T00:00:00Z',
            properties: {},
            children: []
          }
        ]
      };

      mockInvoke.mockResolvedValueOnce(mockTree);

      const result = await adapter.getDescendants('root-1');

      expect(result).toHaveLength(3);
      expect(result.map((n) => n.id)).toEqual(['child-1', 'child-2', 'grandchild-1']);
      // One get_children_tree round trip — not one get_children call per descendant.
      expect(mockInvoke).toHaveBeenCalledTimes(1);
      expect(mockInvoke).toHaveBeenCalledWith('get_children_tree', { parentId: 'root-1' });
    });

    it('should fall back to a per-level get_children BFS when get_children_tree fails', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const level1: Node[] = [
        { lifecycleStatus: 'active', id: 'child-1', nodeType: 'text', content: 'Child 1', version: 1, createdAt: '2025-01-01T00:00:00Z', modifiedAt: '2025-01-01T00:00:00Z', properties: {} },
        { lifecycleStatus: 'active', id: 'child-2', nodeType: 'text', content: 'Child 2', version: 1, createdAt: '2025-01-01T00:00:00Z', modifiedAt: '2025-01-01T00:00:00Z', properties: {} }
      ];
      const level2: Node[] = [
        { lifecycleStatus: 'active', id: 'grandchild-1', nodeType: 'text', content: 'Grandchild', version: 1, createdAt: '2025-01-01T00:00:00Z', modifiedAt: '2025-01-01T00:00:00Z', properties: {} }
      ];

      mockInvoke
        // get_children_tree refuses the subtree (e.g. past MAX_TREE_NODES).
        .mockRejectedValueOnce(new Error('Subtree too large'))
        .mockResolvedValueOnce(level1)
        .mockResolvedValueOnce(level2)
        .mockResolvedValueOnce([])
        .mockResolvedValueOnce([]);

      const result = await adapter.getDescendants('root-1');

      expect(result).toHaveLength(3);
      expect(result.map((n) => n.id)).toEqual(['child-1', 'child-2', 'grandchild-1']);
      // 1 failed get_children_tree call + 4 get_children calls (root, child-1, child-2, grandchild-1).
      expect(mockInvoke).toHaveBeenCalledTimes(5);
    });

    it('should get children tree via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockTree: NodeWithChildren = {
        id: 'parent-1',
        nodeType: 'text',
        content: 'Parent',
        version: 1,
        createdAt: '2025-01-01T00:00:00Z',
        modifiedAt: '2025-01-01T00:00:00Z',
        properties: {},
        children: []
      };

      mockInvoke.mockResolvedValueOnce(mockTree);

      const result = await adapter.getChildrenTree('parent-1');

      expect(result).toEqual(mockTree);
      expect(mockInvoke).toHaveBeenCalledWith('get_children_tree', { parentId: 'parent-1' });
    });

    it('should return null for empty tree response from IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce({});

      const result = await adapter.getChildrenTree('non-existent');

      expect(result).toBeNull();
    });

    it('should look up the parent via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce({ id: 'chat-1', title: null, nodeType: 'ai-chat-native' });

      const result = await adapter.getParent('msg-1');

      expect(mockInvoke).toHaveBeenCalledWith('get_parent', { nodeId: 'msg-1' });
      expect(result?.id).toBe('chat-1');
    });

    it('should move node via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce(undefined);

      await adapter.moveNode('node-1', 1, 'new-parent', { type: 'after', siblingId: 'sibling-1' });

      expect(mockInvoke).toHaveBeenCalledWith('move_node', {
        nodeId: 'node-1',
        version: 1,
        newParentId: 'new-parent',
        insertPosition: { type: 'after', siblingId: 'sibling-1' }
      });
    });
  });

  describe('Mention Operations', () => {
    it('should create mention via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce(undefined);

      await adapter.createMention('source-1', 'target-1');

      expect(mockInvoke).toHaveBeenCalledWith('create_node_mention', {
        mentioningNodeId: 'source-1',
        mentionedNodeId: 'target-1'
      });
    });

    it('should delete mention via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce(undefined);

      await adapter.deleteMention('source-1', 'target-1');

      expect(mockInvoke).toHaveBeenCalledWith('delete_node_mention', {
        mentioningNodeId: 'source-1',
        mentionedNodeId: 'target-1'
      });
    });

    it('should get outgoing mentions via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce(['target-1', 'target-2']);

      const result = await adapter.getOutgoingMentions('node-1');

      expect(result).toEqual(['target-1', 'target-2']);
      expect(mockInvoke).toHaveBeenCalledWith('get_outgoing_mentions', { nodeId: 'node-1' });
    });

    it('should get incoming mentions via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce(['source-1', 'source-2']);

      const result = await adapter.getIncomingMentions('node-1');

      expect(result).toEqual(['source-1', 'source-2']);
      expect(mockInvoke).toHaveBeenCalledWith('get_incoming_mentions', { nodeId: 'node-1' });
    });

    it('should get mentioning containers via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const references = [
        { id: 'root-1', title: 'Root One', nodeType: 'text' },
        { id: 'root-2', title: 'Root Two', nodeType: 'task' }
      ];
      mockInvoke.mockResolvedValueOnce(references);

      const result = await adapter.getMentioningContainers('node-1');

      expect(result).toEqual(references);
      expect(mockInvoke).toHaveBeenCalledWith('get_mentioning_roots', { nodeId: 'node-1' });
    });
  });

  describe('Query Operations', () => {
    it('should query nodes via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockResults: Node[] = [
        { lifecycleStatus: 'active', id: 'result-1', nodeType: 'text', content: 'Result', version: 1, createdAt: '2025-01-01T00:00:00Z', modifiedAt: '2025-01-01T00:00:00Z', properties: {} }
      ];

      mockInvoke.mockResolvedValueOnce(mockResults);

      const query: NodeQuery = { contentContains: 'test' };
      const result = await adapter.queryNodes(query);

      expect(result).toEqual(mockResults);
      expect(mockInvoke).toHaveBeenCalledWith('query_nodes_simple', { query });
    });

    it('should perform mention autocomplete via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockResults: Node[] = [
        { lifecycleStatus: 'active', id: 'match-1', nodeType: 'text', content: 'Match', version: 1, createdAt: '2025-01-01T00:00:00Z', modifiedAt: '2025-01-01T00:00:00Z', properties: {} }
      ];

      mockInvoke.mockResolvedValueOnce(mockResults);

      const result = await adapter.mentionAutocomplete('match', 5);

      expect(result).toEqual(mockResults);
      expect(mockInvoke).toHaveBeenCalledWith('mention_autocomplete', {
        query: 'match',
        limit: 5
      });
    });
  });

  describe('Composite Operations', () => {
    it('should create container node via IPC with snake_case fields', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce('container-id');

      const input: CreateContainerInput = {
        content: 'Container',
        nodeType: 'text',
        properties: { key: 'value' },
        mentionedBy: 'parent-1'
      };

      const result = await adapter.createContainerNode(input);

      expect(result).toBe('container-id');
      expect(mockInvoke).toHaveBeenCalledWith('create_root_node', {
        input: {
          content: 'Container',
          node_type: 'text',
          properties: { key: 'value' },
          mentioned_by: 'parent-1'
        }
      });
    });

    it('should handle createContainerNode with minimal input', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce('container-id');

      const input: CreateContainerInput = {
        content: 'Container',
        nodeType: 'text'
      };

      await adapter.createContainerNode(input);

      expect(mockInvoke).toHaveBeenCalledWith('create_root_node', {
        input: expect.objectContaining({
          properties: {},
          mentioned_by: undefined
        })
      });
    });
  });

  describe('Schema Operations', () => {
    it('should get all schemas via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockSchemas: SchemaNode[] = [
        {
          lifecycleStatus: 'active' as const,
          properties: {},
          id: 'schema-1',
          nodeType: 'schema',
          content: 'Schema',
          version: 1,
          createdAt: '2025-01-01T00:00:00Z',
          modifiedAt: '2025-01-01T00:00:00Z',
          isCore: true,
          schemaVersion: 1,
          relationships: [],
          fields: []
        }
      ];

      mockInvoke.mockResolvedValueOnce(mockSchemas);

      const result = await adapter.getAllSchemas();

      expect(result).toEqual(mockSchemas);
      expect(mockInvoke).toHaveBeenCalledWith('get_all_schemas');
    });

    it('should get specific schema via IPC', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      const mockSchema: SchemaNode = {
        lifecycleStatus: 'active' as const,
        properties: {},
        id: 'schema-1',
        nodeType: 'schema',
        content: 'Schema',
        version: 1,
        createdAt: '2025-01-01T00:00:00Z',
        modifiedAt: '2025-01-01T00:00:00Z',
        isCore: false,
        schemaVersion: 1,
        relationships: [
          {
            name: 'owned_by',
            targetType: 'owner',
            direction: 'out',
            cardinality: 'one',
            reverseName: 'tickets',
            reverseCardinality: 'many'
          }
        ],
        extends: 'ticket',
        titleTemplate: '{severity}',
        fields: []
      };

      mockInvoke.mockResolvedValueOnce(mockSchema);

      const result = await adapter.getSchema('schema-1');

      expect(result).toEqual(mockSchema);
      // The typed schema arrives whole: its relationships and the type it extends.
      expect(result.relationships.map((r) => r.name)).toEqual(['owned_by']);
      expect(result.extends).toBe('ticket');
      expect(result.titleTemplate).toBe('{severity}');
      expect(mockInvoke).toHaveBeenCalledWith('get_schema_definition', { schemaId: 'schema-1' });
    });
  });

  describe('Lazy Loading of Tauri API', () => {
    it('should lazy load invoke function on first use', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValueOnce(null);

      await adapter.getNode('test-id');

      expect(mockInvoke).toHaveBeenCalled();
    });

    it('should reuse cached invoke function', async () => {
      const { getBackendAdapter } = await import('$lib/services/backend-adapter');
      const adapter = getBackendAdapter();

      mockInvoke.mockResolvedValue(null);

      await adapter.getNode('test-1');
      await adapter.getNode('test-2');

      expect(mockInvoke).toHaveBeenCalledTimes(2);
    });
  });
});

describe('Backend Adapter - Environment Detection', () => {
  let originalEnv: string | undefined;

  beforeEach(() => {
    originalEnv = process.env.NODE_ENV;
    vi.resetModules();
  });

  afterEach(() => {
    delete (globalThis.window as Window & { __TAURI__?: unknown }).__TAURI__;
    delete (globalThis.window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;

    if (originalEnv) {
      vi.stubEnv('NODE_ENV', originalEnv);
    }
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  it('should return MockAdapter in test environment', async () => {
    vi.stubEnv('NODE_ENV', 'test');

    const { getBackendAdapter } = await import('$lib/services/backend-adapter');
    const adapter = getBackendAdapter();

    const result = await adapter.getNode('any-id');
    expect(result).toBeNull();
  });

  it('should prioritize test environment over Tauri', async () => {
    vi.stubEnv('NODE_ENV', 'test');
    (globalThis.window as Window & { __TAURI__?: unknown }).__TAURI__ = {};

    const { getBackendAdapter } = await import('$lib/services/backend-adapter');
    const adapter = getBackendAdapter();

    const result = await adapter.createNode({ id: 'test', nodeType: 'text', content: 'test' });
    expect(result).toEqual({ id: 'mock-id', placement: null });
  });

  it('should export singleton backendAdapter instance', async () => {
    const module = await import('$lib/services/backend-adapter');

    expect(module.backendAdapter).toBeDefined();
    expect(typeof module.backendAdapter.createNode).toBe('function');
    expect(typeof module.backendAdapter.getNode).toBe('function');
  });

  it('should implement complete BackendAdapter interface', async () => {
    const { backendAdapter } = await import('$lib/services/backend-adapter');

    expect(typeof backendAdapter.createNode).toBe('function');
    expect(typeof backendAdapter.getNode).toBe('function');
    expect(typeof backendAdapter.updateNode).toBe('function');
    expect(typeof backendAdapter.updateTaskNode).toBe('function');
    expect(typeof backendAdapter.deleteNode).toBe('function');
    expect(typeof backendAdapter.getChildren).toBe('function');
    expect(typeof backendAdapter.getDescendants).toBe('function');
    expect(typeof backendAdapter.getChildrenTree).toBe('function');
    expect(typeof backendAdapter.moveNode).toBe('function');
    expect(typeof backendAdapter.createMention).toBe('function');
    expect(typeof backendAdapter.deleteMention).toBe('function');
    expect(typeof backendAdapter.getOutgoingMentions).toBe('function');
    expect(typeof backendAdapter.getIncomingMentions).toBe('function');
    expect(typeof backendAdapter.getMentioningContainers).toBe('function');
    expect(typeof backendAdapter.queryNodes).toBe('function');
    expect(typeof backendAdapter.mentionAutocomplete).toBe('function');
    expect(typeof backendAdapter.createContainerNode).toBe('function');
    expect(typeof backendAdapter.getAllSchemas).toBe('function');
    expect(typeof backendAdapter.getSchema).toBe('function');
  });
});
