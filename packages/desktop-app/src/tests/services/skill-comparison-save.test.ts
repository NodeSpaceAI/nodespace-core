/**
 * A save that changes what a skill is found by — its name, `useFor` or
 * `notFor` — asks for the skills closest to it, once per persisted save and
 * never once per keystroke, and the store holds what comes back for the
 * skill's form. Any other save does not ask.
 */

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { SharedNodeStore } from '../../lib/services/shared-node-store.svelte';
import { SimplePersistenceCoordinator } from '../../lib/services/persistence-coordinator';
import { backendAdapter } from '../../lib/services/backend-adapter';
import type { SkillComparison } from '../../lib/services/adapter-core';
import { skillComparisons } from '../../lib/stores/skill-comparisons.svelte';
import type { Node, SkillNode } from '../../lib/types';
import { buildNode } from '../helpers/builders';

const dbSource = { type: 'database' as const, reason: 'initial-load' };
const viewerSource = { type: 'viewer' as const, viewerId: 'pane-1' };

const comparison: SkillComparison = {
  closest: [
    { id: 'other', name: 'Travel claims', similarity: 0.82, useFor: 'File a claim', notFor: null }
  ],
  unavailable: null
};

describe('saving a skill asks for its closest skills', () => {
  let store: SharedNodeStore;

  beforeEach(() => {
    SharedNodeStore.resetInstance();
    SimplePersistenceCoordinator.resetInstance();
    store = SharedNodeStore.getInstance();
    skillComparisons.clear();
  });

  afterEach(() => {
    store.clearAll();
    SharedNodeStore.resetInstance();
    vi.restoreAllMocks();
  });

  it('asks once for a rename typed a keystroke at a time, after it is persisted', async () => {
    store.setNode(
      buildNode({
        id: 's1',
        nodeType: 'skill',
        content: 'Expense reports',
        useFor: 'File expenses'
      }),
      dbSource
    );
    const comparing = vi
      .spyOn(backendAdapter, 'updateNodeComparingSkills')
      .mockImplementation(async (id, version, update) => ({
        node: {
          ...buildNode({
            id,
            nodeType: 'skill',
            content: 'Expense reports'
          }),
          ...update,
          version: version + 1
        } as Node,
        skillComparison: comparison
      }));
    const plain = vi.spyOn(backendAdapter, 'updateNode');

    for (const content of ['E', 'Ex', 'Exp']) {
      store.updateNode('s1', { content }, viewerSource);
    }
    // Nothing is shown while the rename is still being typed.
    expect(skillComparisons.shown.find((s) => s.nodeId === 's1')?.comparison).toBeUndefined();

    await vi.waitFor(() => expect(comparing).toHaveBeenCalledTimes(1), { timeout: 2000 });
    expect(comparing).toHaveBeenCalledWith('s1', 1, { content: 'Exp' });
    expect(plain).not.toHaveBeenCalled();
    await vi.waitFor(() =>
      expect(skillComparisons.shown.find((s) => s.nodeId === 's1')?.comparison).toEqual(comparison)
    );
    // The toast names the skill as the save wrote it.
    expect(skillComparisons.shown.find((s) => s.nodeId === 's1')?.skillName).toBe('Exp');
  });

  it('does not ask when the node renamed is not a skill', async () => {
    store.setNode(
      buildNode({
        id: 't1',
        content: 'Expense reports'
      }),
      dbSource
    );
    const comparing = vi.spyOn(backendAdapter, 'updateNodeComparingSkills');
    const plain = vi.spyOn(backendAdapter, 'updateNode').mockImplementation(
      async (id, version, update) =>
        ({
          ...buildNode({
            id,
            content: 'Expense reports'
          }),
          ...update,
          version: version + 1
        }) as Node
    );

    store.updateNode('t1', { content: 'Hello' }, viewerSource);

    await vi.waitFor(() => expect(plain).toHaveBeenCalledTimes(1), { timeout: 2000 });
    expect(comparing).not.toHaveBeenCalled();
  });

  it('asks once for a useFor typed a keystroke at a time, after the debounce', async () => {
    store.setNode(
      buildNode({
        id: 's1',
        nodeType: 'skill',
        content: 'Expense reports',
        useFor: 'File expenses'
      }),
      dbSource
    );
    const typed = vi
      .spyOn(backendAdapter, 'updateSkillNode')
      .mockImplementation(async (id, version, update) => ({
        node: {
          ...buildNode({
            id,
            nodeType: 'skill',
            content: 'Expense reports'
          }),
          ...update,
          version: version + 1
        } as SkillNode,
        skillComparison: comparison
      }));

    for (const useFor of ['F', 'Fi', 'Fil']) {
      store.updateSkillNode('s1', { useFor }, viewerSource);
    }
    expect(typed).not.toHaveBeenCalled();

    await vi.waitFor(() => expect(typed).toHaveBeenCalledTimes(1), { timeout: 2000 });
    expect(typed).toHaveBeenCalledWith('s1', 1, { useFor: 'Fil' }, true);
    await vi.waitFor(() =>
      expect(skillComparisons.shown.find((s) => s.nodeId === 's1')?.comparison).toEqual(comparison)
    );
  });

  it('sends a change to the tools at once and does not ask', async () => {
    store.setNode(
      buildNode({
        id: 's1',
        nodeType: 'skill',
        content: 'Expense reports',
        useFor: 'File expenses'
      }),
      dbSource
    );
    const typed = vi
      .spyOn(backendAdapter, 'updateSkillNode')
      .mockImplementation(async (id, version, update) => ({
        node: {
          ...buildNode({
            id,
            nodeType: 'skill',
            content: 'Expense reports'
          }),
          ...update,
          version: version + 1
        } as SkillNode,
        skillComparison: null
      }));

    store.updateSkillNode('s1', { toolWhitelist: ['get_node'] }, viewerSource);

    await vi.waitFor(() => expect(typed).toHaveBeenCalledTimes(1), { timeout: 100 });
    expect(typed).toHaveBeenCalledWith('s1', 1, { toolWhitelist: ['get_node'] }, false);
  });

  it('keeps the list a later save without a comparison returns, until it is dismissed', async () => {
    store.setNode(
      buildNode({
        id: 's1',
        nodeType: 'skill',
        content: 'Expense reports',
        useFor: 'File expenses'
      }),
      dbSource
    );
    skillComparisons.record('s1', 'Expense reports', comparison);
    vi.spyOn(backendAdapter, 'updateSkillNode').mockImplementation(async (id, version, update) => ({
      node: {
        ...buildNode({
          id,
          nodeType: 'skill',
          content: 'Expense reports'
        }),
        ...update,
        version: version + 1
      } as SkillNode,
      skillComparison: null
    }));

    store.updateSkillNode('s1', { maxIterations: 3 }, viewerSource);
    await vi.waitFor(() => expect(store.getNode('s1')?.version).toBe(2));

    expect(skillComparisons.shown.find((s) => s.nodeId === 's1')?.comparison).toEqual(comparison);
    skillComparisons.dismiss('s1');
    expect(skillComparisons.shown.find((s) => s.nodeId === 's1')?.comparison).toBeUndefined();
  });
});
