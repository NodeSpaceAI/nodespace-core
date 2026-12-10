/**
 * GenericSchemaForm on a skill: the close skills its saves returned are shown
 * under the form, and hidden while the skill's use_for or not_for is being
 * typed in, so nothing appears mid-typing. Focus in any other field leaves
 * them shown.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import type { SchemaField, SchemaNode } from '$lib/types/schema-node';
import type { Node } from '$lib/types';

import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

const loadNodeRelationshipsView = vi.fn();
vi.mock('$lib/services/relationship-viewer-service', () => ({
  loadNodeRelationshipsView: (...args: unknown[]) => loadNodeRelationshipsView(...args)
}));

import GenericSchemaForm from '$lib/components/schema/generic-schema-form.svelte';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';

function textField(name: string, friendlyName: string): SchemaField {
  return { name, friendlyName, type: 'text', protection: 'user', indexed: false, required: false };
}

const SKILL_SCHEMA: SchemaNode = {
  id: 'skill',
  content: 'Skill',
  createdAt: '2026-01-01T00:00:00Z',
  modifiedAt: '2026-01-01T00:00:00Z',
  version: 1,
  isCore: true,
  schemaVersion: 1,
  fields: [textField('use_for', 'Use For'), textField('not_for', 'Not For'), textField('notes', 'Notes')]
} as SchemaNode;

const skill = {
  id: 'skill-1',
  nodeType: 'skill',
  content: 'Expense reports',
  createdAt: '2026-01-01T00:00:00Z',
  modifiedAt: '2026-01-01T00:00:00Z',
  version: 2,
  properties: {},
  useFor: 'File an expense report'
} as unknown as Node;

function input(id: string): HTMLInputElement {
  const el = document.getElementById(`generic-skill-1-${id}`) as HTMLInputElement | null;
  if (!el) throw new Error(`field ${id} not rendered`);
  return el;
}

beforeEach(() => {
  vi.spyOn(sharedNodeStore, 'getNode').mockReturnValue(skill);
  vi.spyOn(sharedNodeStore, 'updateNode').mockImplementation(() => {});
  loadNodeRelationshipsView.mockResolvedValue({ nodeType: 'skill', groups: [] });
  skillComparisons.record('skill-1', {
    closest: [{ id: 'other', name: 'Travel claims', similarity: 0.8, useFor: 'File a claim', notFor: null }],
    unavailable: null
  });
});

afterEach(() => {
  cleanup();
  skillComparisons.clear();
  vi.restoreAllMocks();
});

describe('GenericSchemaForm close skills', () => {
  it('hides them while use_for or not_for is being edited, and shows them after', async () => {
    render(GenericSchemaForm, { props: { nodeId: 'skill-1', schema: SKILL_SCHEMA, autoOpen: true } });
    expect(screen.queryByTestId('skill-comparison')).not.toBeNull();

    for (const field of ['use_for', 'not_for']) {
      await fireEvent.focusIn(input(field));
      await tick();
      expect(screen.queryByTestId('skill-comparison')).toBeNull();

      await fireEvent.focusOut(input(field));
      await tick();
      expect(screen.queryByTestId('skill-comparison')).not.toBeNull();
    }
  });

  it('leaves them shown while another field is edited', async () => {
    render(GenericSchemaForm, { props: { nodeId: 'skill-1', schema: SKILL_SCHEMA, autoOpen: true } });

    await fireEvent.focusIn(input('notes'));
    await tick();

    expect(screen.queryByTestId('skill-comparison')).not.toBeNull();
  });

  it('ends its editing when the form goes away with the field focused', async () => {
    const { unmount } = render(GenericSchemaForm, {
      props: { nodeId: 'skill-1', schema: SKILL_SCHEMA, autoOpen: true }
    });
    await fireEvent.focusIn(input('use_for'));
    expect(skillComparisons.isEditing('skill-1')).toBe(true);

    unmount();

    expect(skillComparisons.isEditing('skill-1')).toBe(false);
  });
});
