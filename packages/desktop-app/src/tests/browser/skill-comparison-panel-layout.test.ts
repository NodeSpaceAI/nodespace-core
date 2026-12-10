/**
 * BaseNodeViewer on a skill — the "Skills close to this one" panel stays
 * inside the form area.
 *
 * The panel sits under the skill's form, inside the viewer's capped form
 * container. A long list scrolls inside the panel instead of spilling over
 * the children area, and the form's header row keeps its height above it,
 * whether the fields are collapsed or open. A short list shows whole.
 * Heights and overflow are layout, which Happy-DOM does not compute, so this
 * needs a real browser.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';
import '../../app.css';
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

const loadNodeRelationshipsView = vi.fn();
vi.mock('$lib/services/relationship-viewer-service', async (importOriginal) => ({
  ...(await importOriginal<typeof import('$lib/services/relationship-viewer-service')>()),
  loadNodeRelationshipsView: (...args: unknown[]) => loadNodeRelationshipsView(...args)
}));

import BaseNodeViewerInContext from '../fixtures/base-node-viewer-in-context.svelte';
import { buildRelationshipsView } from '$lib/services/relationship-grouping';
import { backendAdapter } from '$lib/services/backend-adapter';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { structureTree } from '$lib/stores/reactive-structure-tree.svelte';
import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
import type { CloseSkill } from '$lib/services/adapter-core';
import type { SchemaField, SchemaNode } from '$lib/types/schema-node';
import type { Node } from '$lib/types';

const SKILL_ID = '5b0d1c7e-2f3a-4e8b-9c6d-7a1e2f3b4c5d';

function textField(name: string, friendlyName: string): SchemaField {
  return { name, friendlyName, type: 'text', protection: 'user', indexed: false, required: false };
}

const SKILL_SCHEMA = {
  id: 'skill',
  content: 'Skill',
  createdAt: '2026-01-01T00:00:00Z',
  modifiedAt: '2026-01-01T00:00:00Z',
  version: 1,
  isCore: true,
  schemaVersion: 1,
  fields: [textField('use_for', "What it's for"), textField('not_for', "What it's NOT for")]
} as unknown as SchemaNode;

const LONG_TEXT =
  'Link, connect or attach one record to another, or record an edge between two nodes: ' +
  'say that a task or note depends on, is blocked by, belongs to, must respect, or points ' +
  'at another record. Ask which records depend on, are blocked by or are linked to a given one.';

function closeSkill(index: number, text: string): CloseSkill {
  return {
    id: `close-${index}`,
    name: `Close skill ${index}`,
    similarity: 0.8 - index / 100,
    useFor: text,
    notFor: text
  };
}

function seedSkill(): void {
  sharedNodeStore.setNode(
    {
      id: SKILL_ID,
      nodeType: 'skill',
      content: 'Expense reports',
      version: 1,
      createdAt: '2026-01-01T00:00:00Z',
      modifiedAt: '2026-01-01T00:00:00Z',
      properties: {},
      useFor: 'File an expense report for travel costs',
      lifecycleStatus: 'active',
      mentions: []
    } as unknown as Node,
    { type: 'database', reason: 'seed' }
  );
}

interface Parts {
  host: HTMLElement;
  form: HTMLElement;
  header: HTMLElement;
  panel: HTMLElement;
  children: HTMLElement;
}

/** Mount the viewer in a host of the given height and wait for the panel. */
async function mountViewer(height: number): Promise<Parts> {
  const host = document.createElement('div');
  host.style.width = '640px';
  host.style.height = `${height}px`;
  document.body.appendChild(host);
  render(BaseNodeViewerInContext, { target: host, props: { nodeId: SKILL_ID } });

  const find = <T extends HTMLElement>(selector: string) => host.querySelector<T>(selector);
  await waitFor(() => {
    expect(find('[data-testid="skill-comparison"]')).toBeTruthy();
    expect(find('.schema-form-header')).toBeTruthy();
  });
  const form = find('.schema-form-container');
  const header = find('.schema-form-header');
  const panel = find('[data-testid="skill-comparison"]');
  const children = find('.node-content-area');
  if (!form || !header || !panel || !children) throw new Error('Viewer parts not rendered');
  return { host, form, header, panel, children };
}

/** The header row is whole and the panel starts below it, both inside the form. */
function expectHeaderAbovePanel({ form, header, panel }: Parts): void {
  const headerBox = header.getBoundingClientRect();
  const panelBox = panel.getBoundingClientRect();
  const formBox = form.getBoundingClientRect();
  const minHeader = parseFloat(
    getComputedStyle(form).getPropertyValue('--viewer-form-header-height')
  );
  expect(headerBox.height).toBeGreaterThanOrEqual(minHeader - 1);
  expect(headerBox.top).toBeGreaterThanOrEqual(formBox.top - 1);
  expect(panelBox.top).toBeGreaterThanOrEqual(headerBox.bottom - 1);
  expect(panelBox.bottom).toBeLessThanOrEqual(formBox.bottom + 1);
}

describe('BaseNodeViewer — close-skills panel layout (browser mode)', () => {
  let host: HTMLElement | undefined;

  beforeEach(() => {
    sharedNodeStore.clearAll();
    skillComparisons.clear();
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('offline')));
    vi.spyOn(backendAdapter, 'getSchema').mockResolvedValue(SKILL_SCHEMA);
    loadNodeRelationshipsView.mockResolvedValue(
      buildRelationshipsView({ nodeId: SKILL_ID, nodeType: 'skill', groups: [] })
    );
    seedSkill();
  });

  afterEach(() => {
    cleanup();
    host?.remove();
    host = undefined;
    structureTree.removeNode(SKILL_ID);
    skillComparisons.clear();
    sharedNodeStore.clearAll();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('scrolls a long list inside the form area under a whole header row', async () => {
    skillComparisons.record(SKILL_ID, {
      closest: [0, 1, 2, 3, 4].map((i) => closeSkill(i, LONG_TEXT)),
      unavailable: null
    });
    const parts = await mountViewer(700);
    host = parts.host;
    const { form, panel, children } = parts;

    // The list is taller than the room it has, so the panel scrolls it.
    expect(panel.scrollHeight).toBeGreaterThan(panel.clientHeight);
    expect(getComputedStyle(panel).overflowY).toBe('auto');
    expectHeaderAbovePanel(parts);

    // Nothing spills over the children area below.
    expect(form.getBoundingClientRect().bottom).toBeLessThanOrEqual(
      children.getBoundingClientRect().top + 1
    );

    // Opening the fields keeps the header row whole and the panel inside.
    parts.header.click();
    await waitFor(() => {
      expect(form.querySelector('.schema-form-scroll input')).toBeTruthy();
    });
    expectHeaderAbovePanel(parts);
  });

  it('shows a short list whole, with nothing to scroll', async () => {
    skillComparisons.record(SKILL_ID, {
      closest: [closeSkill(0, 'Submit a claim for travel')],
      unavailable: null
    });
    const parts = await mountViewer(700);
    host = parts.host;

    expect(parts.panel.scrollHeight).toBeLessThanOrEqual(parts.panel.clientHeight);
    expectHeaderAbovePanel(parts);
  });
});
