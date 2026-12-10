/**
 * SkillComparisonPanel: the skills closest to a skill, as its last save that
 * asked returned them. Each is listed by name, which opens it beside the
 * viewer, with what it is for and not for, and no score. A comparison that
 * could not run says why. Dismissing it hides it.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent } from '@testing-library/svelte';
import { tick } from 'svelte';

import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

import SkillComparisonPanel from '$lib/components/schema/skill-comparison-panel.svelte';
import { getNavigationService } from '$lib/services/navigation-service';
import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';

describe('SkillComparisonPanel', () => {
  afterEach(() => {
    cleanup();
    skillComparisons.clear();
    vi.restoreAllMocks();
  });

  it('lists each close skill with what it is for and not for, without a score', () => {
    skillComparisons.record('s1', {
      closest: [
        {
          id: 'a',
          name: 'Travel claims',
          similarity: 0.82,
          useFor: 'File a travel claim',
          notFor: 'Expense reports'
        },
        { id: 'b', name: 'Invoices', similarity: 0.61, useFor: 'Pay an invoice', notFor: null }
      ],
      unavailable: null
    });

    const { getByTestId, getAllByRole } = render(SkillComparisonPanel, { nodeId: 's1' });

    const items = getAllByRole('listitem').map((li) => li.textContent ?? '');
    expect(items).toHaveLength(2);
    expect(items[0]).toContain('Travel claims');
    expect(items[0]).toContain('For: File a travel claim');
    expect(items[0]).toContain('Not for: Expense reports');
    expect(items[1]).toContain('Invoices');
    expect(items[1]).not.toContain('Not for');
    const text = getByTestId('skill-comparison').textContent ?? '';
    expect(text).not.toMatch(/0\.82|82\s*%/);
  });

  it('opens a listed skill beside the viewer', async () => {
    skillComparisons.record('s1', {
      closest: [{ id: 'a', name: 'Travel claims', similarity: 0.8, useFor: 'x', notFor: null }],
      unavailable: null
    });
    const navigate = vi
      .spyOn(getNavigationService(), 'navigateToNodeInOtherPane')
      .mockResolvedValue();
    const { getByRole } = render(SkillComparisonPanel, { nodeId: 's1' });

    await fireEvent.click(getByRole('button', { name: 'Travel claims' }));

    expect(navigate).toHaveBeenCalledWith('a');
  });

  it('says why when the comparison could not run', () => {
    skillComparisons.record('s1', {
      closest: [],
      unavailable: 'the embedding model is not loaded'
    });

    const { getByTestId } = render(SkillComparisonPanel, { nodeId: 's1' });

    expect(getByTestId('skill-comparison').textContent).toContain(
      'could not run: the embedding model is not loaded'
    );
  });

  it('shows nothing when no skill is close, or nothing was compared', () => {
    skillComparisons.record('s1', { closest: [], unavailable: null });

    const { queryByTestId } = render(SkillComparisonPanel, { nodeId: 's1' });
    expect(queryByTestId('skill-comparison')).toBeNull();

    cleanup();
    const other = render(SkillComparisonPanel, { nodeId: 's2' });
    expect(other.queryByTestId('skill-comparison')).toBeNull();
  });

  it('is hidden while the skill is being edited, and shows the latest list after', async () => {
    skillComparisons.record('s1', {
      closest: [{ id: 'a', name: 'Travel claims', similarity: 0.8, useFor: 'x', notFor: null }],
      unavailable: null
    });
    skillComparisons.beginEditing('s1', 'field');
    const { queryByTestId, getByTestId } = render(SkillComparisonPanel, { nodeId: 's1' });
    expect(queryByTestId('skill-comparison')).toBeNull();

    skillComparisons.record('s1', {
      closest: [{ id: 'b', name: 'Invoices', similarity: 0.7, useFor: 'y', notFor: null }],
      unavailable: null
    });
    skillComparisons.endEditing('s1', 'field');
    await tick();

    expect(getByTestId('skill-comparison').textContent).toContain('Invoices');
    expect(getByTestId('skill-comparison').textContent).not.toContain('Travel claims');
  });

  it('hides the list when dismissed', async () => {
    skillComparisons.record('s1', {
      closest: [{ id: 'a', name: 'Travel claims', similarity: 0.8, useFor: 'x', notFor: null }],
      unavailable: null
    });
    const { getByRole, queryByTestId } = render(SkillComparisonPanel, { nodeId: 's1' });

    await fireEvent.click(getByRole('button', { name: 'Dismiss' }));
    await tick();

    expect(queryByTestId('skill-comparison')).toBeNull();
    expect(skillComparisons.get('s1')).toBeUndefined();
  });
});
