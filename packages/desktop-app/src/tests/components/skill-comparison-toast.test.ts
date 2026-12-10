/**
 * SkillComparisonToast: after a skill's save returns close skills, a toast
 * names the skill and lists each close skill as a link that opens it in the
 * other pane, with no description or score. It says why when the comparison
 * could not run, can be dismissed, and shows nothing while the skill is being
 * edited.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent } from '@testing-library/svelte';
import { tick } from 'svelte';

const navigateToNodeInOtherPane = vi.fn();
vi.mock('$lib/services/navigation-service', () => ({
  getNavigationService: () => ({ navigateToNodeInOtherPane })
}));

import SkillComparisonToast from '$lib/components/skill-comparison-toast.svelte';
import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';

beforeEach(() => {
  skillComparisons.clear();
});

afterEach(() => {
  cleanup();
  skillComparisons.clear();
  navigateToNodeInOtherPane.mockReset();
  vi.restoreAllMocks();
});

describe('SkillComparisonToast', () => {
  it('lists the close skills by name only, as links that open them in the other pane', async () => {
    skillComparisons.record('s1', 'Expense reports', {
      closest: [
        { id: 'a', name: 'Travel claims', similarity: 0.8, useFor: 'File a claim', notFor: 'Booking travel' },
        { id: 'b', name: 'Weekly planning', similarity: 0.6, useFor: 'Plan the week', notFor: null }
      ],
      unavailable: null
    });
    const { getByTestId, getByRole } = render(SkillComparisonToast);

    const toast = getByTestId('skill-comparison-toast');
    expect(toast.textContent).toContain('Skills close to “Expense reports”');
    const links = [...toast.querySelectorAll('li button')].map((b) => b.textContent?.trim());
    expect(links).toEqual(['Travel claims', 'Weekly planning']);
    expect(toast.textContent).not.toContain('File a claim');
    expect(toast.textContent).not.toContain('Booking travel');
    expect(toast.textContent).not.toContain('0.8');

    await fireEvent.click(getByRole('button', { name: 'Weekly planning' }));
    expect(navigateToNodeInOtherPane).toHaveBeenCalledWith('b');
  });

  it('says why when the comparison could not run', () => {
    skillComparisons.record('s1', 'Expense reports', { closest: [], unavailable: 'the model is not loaded' });
    const { getByTestId } = render(SkillComparisonToast);

    expect(getByTestId('skill-comparison-toast').textContent).toContain(
      'Could not compare “Expense reports” with other skills: the model is not loaded'
    );
  });

  it('goes away when dismissed', async () => {
    skillComparisons.record('s1', 'Expense reports', {
      closest: [{ id: 'a', name: 'Travel claims', similarity: 0.8, useFor: 'x', notFor: null }],
      unavailable: null
    });
    const { getByRole, queryByTestId } = render(SkillComparisonToast);

    await fireEvent.click(getByRole('button', { name: 'Dismiss notification' }));

    expect(queryByTestId('skill-comparison-toast')).toBeNull();
  });

  it('shows nothing while the skill is being edited, and the list once editing ends', async () => {
    skillComparisons.beginEditing('s1', 'field');
    skillComparisons.record('s1', 'Expense reports', {
      closest: [{ id: 'a', name: 'Travel claims', similarity: 0.8, useFor: 'x', notFor: null }],
      unavailable: null
    });
    const { queryByTestId } = render(SkillComparisonToast);
    expect(queryByTestId('skill-comparison-toast')).toBeNull();

    skillComparisons.endEditing('s1', 'field');
    await tick();

    expect(queryByTestId('skill-comparison-toast')).not.toBeNull();
  });
});
