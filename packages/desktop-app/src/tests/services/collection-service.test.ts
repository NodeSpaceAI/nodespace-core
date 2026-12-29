import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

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

import { collectionService } from '$lib/services/collection-service';
import { buildNode } from '../helpers/builders';

describe('getCollectionService dispatcher', () => {
  const ORIGINAL_NODE_ENV = process.env.NODE_ENV;

  beforeEach(() => {
    vi.resetModules();
  });

  afterEach(() => {
    process.env.NODE_ENV = ORIGINAL_NODE_ENV;
    // Was unstubbed at the end of the test body, which a failing assertion skips —
    // leaving a stubbed fetch for the rest of the fork. The sibling describe already
    // does it here.
    vi.unstubAllGlobals();
    Reflect.deleteProperty(window, '__TAURI_INTERNALS__');
    Reflect.deleteProperty(window, '__TAURI__');
  });

  it('returns a MockCollectionService when isTestEnvironment() is true', async () => {
    process.env.NODE_ENV = 'test';

    const { collectionService: svc } = await import('$lib/services/collection-service');
    const invokeMock = vi.mocked((await import('@tauri-apps/api/core')).invoke);
    invokeMock.mockReset();
    const result = await svc.getAllCollections();

    expect(result).toEqual([]);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('returns a TauriCollectionService when not in the test environment', async () => {
    process.env.NODE_ENV = 'development';
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};

    const { collectionService: svc } = await import('$lib/services/collection-service');
    const invokeMock = vi.mocked((await import('@tauri-apps/api/core')).invoke);
    invokeMock.mockResolvedValueOnce([]);

    await svc.getAllCollections();

    expect(invokeMock).toHaveBeenCalledWith('get_all_collections');
  });
});

describe('TauriCollectionService', () => {
  const ORIGINAL_NODE_ENV = process.env.NODE_ENV;

  beforeEach(() => {
    vi.resetModules();
  });

  afterEach(() => {
    process.env.NODE_ENV = ORIGINAL_NODE_ENV;
    Reflect.deleteProperty(window, '__TAURI_INTERNALS__');
  });

  async function loadTauriService() {
    process.env.NODE_ENV = 'development';
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    const { collectionService: svc } = await import('$lib/services/collection-service');
    const invokeMock = vi.mocked((await import('@tauri-apps/api/core')).invoke);
    invokeMock.mockReset();
    return { svc, invokeMock };
  }

  it('getAllCollections invokes get_all_collections', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce([]);

    await svc.getAllCollections();

    expect(invokeMock).toHaveBeenCalledWith('get_all_collections');
  });

  it('getCollectionMembers invokes get_collection_members with collectionId', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce([]);

    await svc.getCollectionMembers('c1');

    expect(invokeMock).toHaveBeenCalledWith('get_collection_members', { collectionId: 'c1' });
  });

  it('getCollectionMembersRecursive invokes get_collection_members_recursive with collectionId', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce([]);

    await svc.getCollectionMembersRecursive('c1');

    expect(invokeMock).toHaveBeenCalledWith('get_collection_members_recursive', { collectionId: 'c1' });
  });

  it('getNodeCollections invokes get_node_collections with nodeId', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce([]);

    await svc.getNodeCollections('n1');

    expect(invokeMock).toHaveBeenCalledWith('get_node_collections', { nodeId: 'n1' });
  });

  it('findCollectionByPath invokes find_collection_by_path with collectionPath', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce(null);

    await svc.findCollectionByPath('hr:policy');

    expect(invokeMock).toHaveBeenCalledWith('find_collection_by_path', { collectionPath: 'hr:policy' });
  });

  it('getCollectionByName invokes get_collection_by_name with name', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce(null);

    await svc.getCollectionByName('Test');

    expect(invokeMock).toHaveBeenCalledWith('get_collection_by_name', { name: 'Test' });
  });

  it('addNodeToCollection invokes add_node_to_collection with nodeId and collectionId', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce(undefined);

    await svc.addNodeToCollection('n1', 'c1');

    expect(invokeMock).toHaveBeenCalledWith('add_node_to_collection', { nodeId: 'n1', collectionId: 'c1' });
  });

  it('addNodeToCollectionPath invokes add_node_to_collection_path with nodeId and collectionPath', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce('new-id');

    const result = await svc.addNodeToCollectionPath('n1', 'hr:policy');

    expect(invokeMock).toHaveBeenCalledWith('add_node_to_collection_path', {
      nodeId: 'n1',
      collectionPath: 'hr:policy'
    });
    expect(result).toBe('new-id');
  });

  it('removeNodeFromCollection invokes remove_node_from_collection with nodeId and collectionId', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce(undefined);

    await svc.removeNodeFromCollection('n1', 'c1');

    expect(invokeMock).toHaveBeenCalledWith('remove_node_from_collection', { nodeId: 'n1', collectionId: 'c1' });
  });

  it('createCollection invokes create_collection with name and description', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce('new-id');

    const result = await svc.createCollection('Test Collection', 'a description');

    expect(invokeMock).toHaveBeenCalledWith('create_collection', {
      name: 'Test Collection',
      description: 'a description'
    });
    expect(result).toBe('new-id');
  });

  it('renameCollection invokes rename_collection with collectionId, version, newName', async () => {
    const { svc, invokeMock } = await loadTauriService();
    const collectionNode = buildNode({
      id: 'c1',
      nodeType: 'collection',
      content: 'New Name',
      createdAt: new Date().toISOString(),
      modifiedAt: new Date().toISOString(),
      version: 2
    });
    invokeMock.mockResolvedValueOnce(collectionNode);

    const result = await svc.renameCollection('c1', 1, 'New Name');

    expect(invokeMock).toHaveBeenCalledWith('rename_collection', {
      collectionId: 'c1',
      version: 1,
      newName: 'New Name'
    });
    expect(result).toEqual(collectionNode);
  });

  it('deleteCollection invokes delete_collection with collectionId and version', async () => {
    const { svc, invokeMock } = await loadTauriService();
    invokeMock.mockResolvedValueOnce(undefined);

    await svc.deleteCollection('c1', 1);

    expect(invokeMock).toHaveBeenCalledWith('delete_collection', { collectionId: 'c1', version: 1 });
  });
});
