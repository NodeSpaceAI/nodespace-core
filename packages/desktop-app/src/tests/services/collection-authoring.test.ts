/**
 * Unit tests for the collection-authoring service — the shared "New node" and
 * "Add existing" logic behind the collection viewer and the sidebar sub-panel.
 */

import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Node } from '$lib/types';
import type { CreateNodeInput } from '$lib/services/adapter-core';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({
    debug: vi.fn(),
    info: vi.fn(),
    warn: vi.fn(),
    error: vi.fn()
  })
}));

import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

vi.mock('$lib/services/backend-adapter', () => ({
  backendAdapter: { createNode: vi.fn() }
}));

vi.mock('$lib/services/collection-service', () => ({
  collectionService: { addNodeToCollection: vi.fn() }
}));

import { invoke } from '@tauri-apps/api/core';
import { backendAdapter } from '$lib/services/backend-adapter';
import { collectionService } from '$lib/services/collection-service';
import { createNodeInCollection, searchAddableNodes } from '$lib/services/collection-authoring';
import { buildNode } from '../helpers/builders';

const invokeMock = vi.mocked(invoke);
const createNodeMock = vi.mocked(backendAdapter.createNode);
const addNodeToCollectionMock = vi.mocked(collectionService.addNodeToCollection);

beforeEach(() => {
  vi.clearAllMocks();
});

describe('createNodeInCollection', () => {
  it('creates an empty text root node filed into the collection in one call, returning the new id', async () => {
    const returnedId = await createNodeInCollection('col-42');

    expect(createNodeMock).toHaveBeenCalledTimes(1);
    const createArg = createNodeMock.mock.calls[0][0] as CreateNodeInput;
    expect(createArg).toEqual(
      expect.objectContaining({
        nodeType: 'text',
        content: '',
        parentId: null,
        collectionId: 'col-42'
      })
    );
    expect(typeof createArg.id).toBe('string');
    expect(createArg.id.length).toBeGreaterThan(0);
    expect(returnedId).toBe(createArg.id);
  });

  it('writes no separate membership edge, so a failed join cannot orphan the node', async () => {
    await createNodeInCollection('col-atomic');
    expect(addNodeToCollectionMock).not.toHaveBeenCalled();
  });

  it('propagates a create failure and never attaches anything', async () => {
    createNodeMock.mockRejectedValueOnce(new Error('collection gone'));
    await expect(createNodeInCollection('col-gone')).rejects.toThrow('collection gone');
    expect(addNodeToCollectionMock).not.toHaveBeenCalled();
  });

  it('mints a distinct id per call', async () => {
    const first = await createNodeInCollection('col-1');
    const second = await createNodeInCollection('col-1');
    expect(first).not.toBe(second);
  });
});

describe('searchAddableNodes', () => {
  it('returns [] without calling the backend for an empty or whitespace query', async () => {
    expect(await searchAddableNodes('', 'col-1', new Set())).toEqual([]);
    expect(await searchAddableNodes('   ', 'col-1', new Set())).toEqual([]);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('trims the query and passes it to search_roots with a limit of 20', async () => {
    invokeMock.mockResolvedValue([]);

    await searchAddableNodes('  hello  ', 'col-1', new Set());

    expect(invokeMock).toHaveBeenCalledWith('search_roots', {
      params: { query: 'hello', limit: 20 }
    });
  });

  it('keeps a task matched by title, which the embeddings-only search could not return', async () => {
    // `search_roots` now merges keyword and semantic hits server-side, so
    // "add existing" can offer a non-embeddable node (ADR-029) whose title the
    // user typed. `task` is a content type, so nothing downstream filters it.
    invokeMock.mockResolvedValue([
      buildNode({ id: 'task-1', nodeType: 'task', content: 'task-1' })
    ]);

    const found = await searchAddableNodes('Draft Q3 architecture review', 'col-1', new Set());

    expect(found.map((n) => n.id)).toEqual(['task-1']);
  });

  it('preserves the backend ranking of the merged result list', async () => {
    // One already-ranked list arrives from the backend; the filter step may
    // only drop rows, never reorder the ones it keeps.
    invokeMock.mockResolvedValue([
      buildNode({ id: 'keyword-hit', nodeType: 'task', content: 'keyword-hit' }),
      buildNode({ id: 'person-1', nodeType: 'person', content: 'person-1' }), // dropped: non-content
      buildNode({ id: 'semantic-hit', content: 'semantic-hit' })
    ]);

    const found = await searchAddableNodes('Draft Q3 architecture review', 'col-1', new Set());

    expect(found.map((n) => n.id)).toEqual(['keyword-hit', 'semantic-hit']);
  });

  it('filters out the collection itself, excluded ids, and non-content node types', async () => {
    const results: Node[] = [
      buildNode({ id: 'text-1', content: 'text-1' }),
      buildNode({ id: 'task-1', nodeType: 'task', content: 'task-1' }),
      buildNode({ id: 'code-1', nodeType: 'code-block', content: 'code-1' }),
      buildNode({ id: 'col-1', content: 'col-1' }), // the collection id itself (even if content type)
      buildNode({ id: 'already-in', content: 'already-in' }), // already a member (excluded)
      buildNode({ id: 'person-1', nodeType: 'person', content: 'person-1' }), // non-content
      buildNode({ id: 'schema-1', nodeType: 'schema', content: 'schema-1' }), // non-content
      buildNode({ id: 'settings-1', nodeType: 'database-settings', content: 'settings-1' }), // non-content
      buildNode({ id: 'other-collection', nodeType: 'collection', content: 'other-collection' }), // non-content
      buildNode({ id: 'divider-1', nodeType: 'horizontal-line', content: 'divider-1' }) // non-content
    ];
    invokeMock.mockResolvedValue(results);

    const out = await searchAddableNodes('acp', 'col-1', new Set(['already-in']));

    // Only genuine, addable content survives, in original order.
    expect(out.map((n) => n.id)).toEqual(['text-1', 'task-1', 'code-1']);
  });

  it('keeps all content nodes when nothing is excluded', async () => {
    const results: Node[] = [
      buildNode({ id: 'a', content: 'a' }),
      buildNode({ id: 'b', nodeType: 'task', content: 'b' }),
      buildNode({ id: 'c', nodeType: 'header', content: 'c' }),
      buildNode({ id: 'd', nodeType: 'date', content: 'd' })
    ];
    invokeMock.mockResolvedValue(results);

    const out = await searchAddableNodes('q', 'col-x', new Set());

    expect(out.map((n) => n.id)).toEqual(['a', 'b', 'c', 'd']);
  });
});
