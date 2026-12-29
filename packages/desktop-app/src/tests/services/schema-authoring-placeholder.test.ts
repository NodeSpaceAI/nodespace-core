import { describe, it, expect, beforeEach, afterEach, vi, type MockInstance } from 'vitest';
import {
  requiredFieldsWithoutDefault,
  missingRequiredFields,
  needsUnsavedPlaceholder,
  createInstancePlaceholder
} from '$lib/services/schema-authoring';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { backendAdapter } from '$lib/services/backend-adapter';
import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
import type { SchemaField, SchemaNode } from '$lib/types/schema-node';
import { buildSchemaField, buildSchemaNode } from '../helpers/builders';

function schema(id: string, fields: SchemaField[]): SchemaNode {
  return buildSchemaNode({
    id,
    content: id,
    fields
  });
}

const skillLike = schema('skill', [
  buildSchemaField({ name: 'use_for', required: true, type: 'text' }),
  buildSchemaField({ name: 'tool_whitelist', required: true, default: [], type: 'array' }),
  buildSchemaField({ name: 'notes', type: 'text' })
]);

describe('placeholder eligibility', () => {
  it('lists only required fields that have no default', () => {
    expect(requiredFieldsWithoutDefault(skillLike).map((f) => f.name)).toEqual(['use_for']);
  });

  it('needs a placeholder only when such a field exists', () => {
    expect(needsUnsavedPlaceholder(skillLike)).toBe(true);
    expect(
      needsUnsavedPlaceholder(schema('note', [buildSchemaField({ name: 'body', type: 'text' })]))
    ).toBe(false);
    expect(
      needsUnsavedPlaceholder(
        schema('note', [
          buildSchemaField({ name: 'body', required: true, default: '', type: 'text' })
        ])
      )
    ).toBe(false);
    expect(needsUnsavedPlaceholder(null)).toBe(false);
  });

  it('decides a typed core type by its schema, like any other', () => {
    // `task.status` is required but defaults to `open`, so a task is created
    // right away; `skill.use_for` has no default, so a skill waits.
    const task = schema('task', [
      buildSchemaField({ name: 'status', required: true, default: 'open', type: 'text' })
    ]);
    expect(needsUnsavedPlaceholder(task)).toBe(false);
    expect(needsUnsavedPlaceholder(skillLike)).toBe(true);
  });

  it('ignores required system-managed fields', () => {
    const s = schema('x', [
      buildSchemaField({ name: 'internal', required: true, protection: 'system', type: 'text' })
    ]);
    expect(needsUnsavedPlaceholder(s)).toBe(false);
  });

  it('reports a blank or absent value as missing', () => {
    const required = requiredFieldsWithoutDefault(skillLike);
    const base = { nodeType: 'skill' } as never;
    expect(
      missingRequiredFields({ ...(base as object), properties: {} } as never, required)
    ).toEqual(['use_for']);
    // A skill's `use_for` is a typed field, read from the top level.
    expect(
      missingRequiredFields({ nodeType: 'skill', properties: {}, useFor: '  ' } as never, required)
    ).toEqual(['use_for']);
    expect(
      missingRequiredFields({ nodeType: 'skill', properties: {}, useFor: 'x' } as never, required)
    ).toEqual([]);
    // A user-defined type's field is read from `properties`.
    const noteRequired = [buildSchemaField({ name: 'body', required: true, type: 'text' })];
    expect(
      missingRequiredFields({ nodeType: 'note', properties: { body: 'x' } } as never, noteRequired)
    ).toEqual([]);
    expect(
      missingRequiredFields({ nodeType: 'note', properties: {} } as never, noteRequired)
    ).toEqual(['body']);
  });
});

describe('createInstancePlaceholder', () => {
  let createNodeSpy: MockInstance<typeof backendAdapter.createNode>;

  beforeEach(() => {
    createNodeSpy = vi
      .spyOn(backendAdapter, 'createNode')
      .mockImplementation(async (input) => ({ id: (input as { id: string }).id, placement: null }));
    vi.spyOn(backendAdapter, 'getNode').mockResolvedValue(null);
  });

  afterEach(() => {
    sharedNodeStore.clearAll();
    vi.restoreAllMocks();
  });

  it('adds a seeded instance to the store without writing to the backend', async () => {
    const node = createInstancePlaceholder(skillLike);
    await new Promise((resolve) => setTimeout(resolve, 10));

    expect(node.nodeType).toBe('skill');
    expect(node.content).toBe('Untitled Skill');
    expect(sharedNodeStore.getNode(node.id)).toBeDefined();
    expect(sharedNodeStore.isUnsavedPlaceholder(node.id)).toBe(true);
    expect(createNodeSpy).not.toHaveBeenCalled();
  });

  it('is created once the required field is filled', async () => {
    const node = createInstancePlaceholder(skillLike);
    const typedSpy = vi.spyOn(backendAdapter, 'updateSkillNode');

    // The form writes a typed field at the top level; the create carries it
    // under its storage name, since a node without it would be rejected.
    sharedNodeStore.updateNode(
      node.id,
      { useFor: 'Summarises a thread', maxIterations: 3 } as never,
      { type: 'viewer', viewerId: 'test' }
    );

    await vi.waitFor(() => expect(createNodeSpy).toHaveBeenCalledTimes(1));
    expect(createNodeSpy.mock.calls[0][0]).toEqual(
      expect.objectContaining({
        id: node.id,
        nodeType: 'skill',
        properties: { use_for: 'Summarises a thread', max_iterations: 3 }
      })
    );
    expect(typedSpy).not.toHaveBeenCalled();
    expect(sharedNodeStore.isUnsavedPlaceholder(node.id)).toBe(false);
  });

  it('asks for the closest skills when it creates the skill, and holds what comes back', async () => {
    const node = createInstancePlaceholder(skillLike);
    const comparison = {
      closest: [{ id: 'other', name: 'Other', similarity: 0.9, useFor: 'Summaries', notFor: null }],
      unavailable: null
    };
    createNodeSpy.mockImplementation(async (input) => ({
      id: (input as { id: string }).id,
      placement: null,
      skillComparison: comparison
    }));

    sharedNodeStore.updateNode(node.id, { useFor: 'Summarises a thread' } as never, {
      type: 'viewer',
      viewerId: 'test'
    });

    await vi.waitFor(() => expect(createNodeSpy).toHaveBeenCalledTimes(1));
    expect(createNodeSpy.mock.calls[0][0]).toEqual(
      expect.objectContaining({ nodeType: 'skill', compareSkills: true })
    );
    await vi.waitFor(() =>
      expect(skillComparisons.shown.find((s) => s.nodeId === node.id)?.comparison).toEqual(
        comparison
      )
    );
  });

  it('creates the skill at the first character and saves the rest, one keystroke at a time', async () => {
    // The form writes on every keystroke. The first character completes the
    // placeholder and starts its create, which must carry `use_for` or
    // the backend rejects the node; the characters typed while that create is
    // in flight are staged, and go out as one typed write once it lands.
    const node = createInstancePlaceholder(skillLike);
    const viewer = { type: 'viewer' as const, viewerId: 'test' };
    const order: string[] = [];
    createNodeSpy.mockImplementation(async (input) => {
      order.push(`create:${JSON.stringify((input as { properties: unknown }).properties)}`);
      return { id: (input as { id: string }).id, placement: null };
    });
    vi.spyOn(backendAdapter, 'updateSkillNode').mockImplementation(async (id, version, update) => {
      order.push(`typed:${JSON.stringify(update)}`);
      return {
        node: { ...node, ...update, id, version: version + 1 },
        skillComparison: null
      } as never;
    });

    for (const useFor of ['S', 'Su', 'Sum']) {
      sharedNodeStore.updateNode(node.id, { useFor } as never, viewer);
    }

    await vi.waitFor(() => expect(order).toHaveLength(2), { timeout: 3000 });
    expect(order).toEqual(['create:{"use_for":"S"}', 'typed:{"useFor":"Sum"}']);
    expect(createNodeSpy).toHaveBeenCalledTimes(1);
    expect(sharedNodeStore.isNodePersisted(node.id)).toBe(true);
  });

  it('creates the skill with the value that completed it, even if it is emptied right after', async () => {
    // A character typed, then deleted: the create has already started with
    // the value that completed the placeholder, so the node exists and
    // the one typed next is saved through the typed update.
    const node = createInstancePlaceholder(skillLike);
    const viewer = { type: 'viewer' as const, viewerId: 'test' };
    const typedSpy = vi
      .spyOn(backendAdapter, 'updateSkillNode')
      .mockImplementation(async (id, version, update) => {
        if (update.useFor === null) throw new Error('useFor cannot be cleared');
        return {
          node: { ...node, ...update, id, version: version + 1 },
          skillComparison: null
        } as never;
      });

    sharedNodeStore.updateNode(node.id, { useFor: 'S' } as never, viewer);
    await vi.waitFor(() => expect(createNodeSpy).toHaveBeenCalledTimes(1), { timeout: 200 });
    expect(createNodeSpy.mock.calls[0][0]).toEqual(
      expect.objectContaining({ properties: { use_for: 'S' } })
    );

    sharedNodeStore.updateNode(node.id, { useFor: null } as never, viewer);
    sharedNodeStore.updateNode(node.id, { useFor: 'Sum' } as never, viewer);

    await vi.waitFor(() =>
      expect(typedSpy.mock.calls.map((call) => call[2])).toContainEqual({ useFor: 'Sum' })
    );
    expect(createNodeSpy).toHaveBeenCalledTimes(1);
    expect(sharedNodeStore.isNodePersisted(node.id)).toBe(true);
  });

  it('creates a user-defined type with its required property', async () => {
    const note = schema('note', [buildSchemaField({ name: 'body', required: true, type: 'text' })]);
    const node = createInstancePlaceholder(note);

    sharedNodeStore.updateNode(
      node.id,
      { properties: { body: 'A thought' } },
      { type: 'viewer', viewerId: 'test' }
    );

    await vi.waitFor(() => expect(createNodeSpy).toHaveBeenCalledTimes(1));
    expect(createNodeSpy.mock.calls[0][0]).toEqual(
      expect.objectContaining({ id: node.id, nodeType: 'note', properties: { body: 'A thought' } })
    );
  });
});
