/**
 * skillComparisons: what the close-skills toast shows and for how long. A
 * comparison is shown only while its skill is not being edited, for SHOW_MS
 * from when it is shown; editing hides it and stops the clock, and leaving
 * the field shows it again for a full SHOW_MS. A skill whose outline row is
 * the node being edited counts as being edited too.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { skillComparisons, SHOW_MS } from '$lib/stores/skill-comparisons.svelte';
import { focusManager } from '$lib/services/focus-manager.svelte';
import type { SkillComparison } from '$lib/services/adapter-core';

const close: SkillComparison = {
  closest: [{ id: 'other', name: 'Travel claims', similarity: 0.8, useFor: 'File a claim', notFor: null }],
  unavailable: null
};

function shownIds(): string[] {
  return skillComparisons.shown.map((s) => s.nodeId);
}

beforeEach(() => {
  vi.useFakeTimers();
  skillComparisons.clear();
});

afterEach(() => {
  focusManager.clearEditing();
  skillComparisons.clear();
  vi.useRealTimers();
});

describe('skillComparisons', () => {
  it('shows a recorded comparison for SHOW_MS, then dismisses it', () => {
    skillComparisons.record('s1', 'Expense reports', close);
    expect(shownIds()).toEqual(['s1']);

    vi.advanceTimersByTime(SHOW_MS - 1);
    expect(shownIds()).toEqual(['s1']);
    vi.advanceTimersByTime(1);
    expect(shownIds()).toEqual([]);
  });

  it('hides it while the skill is edited and shows it for a full SHOW_MS after', () => {
    skillComparisons.beginEditing('s1', 'field');
    skillComparisons.record('s1', 'Expense reports', close);
    expect(shownIds()).toEqual([]);

    // The clock does not run while the user is typing.
    vi.advanceTimersByTime(SHOW_MS * 2);
    skillComparisons.endEditing('s1', 'field');
    expect(shownIds()).toEqual(['s1']);

    vi.advanceTimersByTime(SHOW_MS - 1);
    expect(shownIds()).toEqual(['s1']);
    vi.advanceTimersByTime(1);
    expect(shownIds()).toEqual([]);
  });

  it('does not let a shown comparison run out while the skill is edited again', () => {
    skillComparisons.record('s1', 'Expense reports', close);
    vi.advanceTimersByTime(SHOW_MS / 2);
    skillComparisons.beginEditing('s1', 'field');

    vi.advanceTimersByTime(SHOW_MS);
    skillComparisons.endEditing('s1', 'field');

    expect(shownIds()).toEqual(['s1']);
  });

  it('hides it while the skill is the outline row being edited, then shows it for a full SHOW_MS', () => {
    focusManager.focusNode('s1', 'pane-1');
    skillComparisons.record('s1', 'Expense reports', close);
    expect(shownIds()).toEqual([]);

    // A rename typed in the row: the clock does not run out while it lasts.
    vi.advanceTimersByTime(SHOW_MS * 2);
    expect(shownIds()).toEqual([]);

    focusManager.clearEditing();
    expect(shownIds()).toEqual(['s1']);
    // The store notices within one check, then counts a full SHOW_MS.
    vi.advanceTimersByTime(250 + SHOW_MS - 1);
    expect(shownIds()).toEqual(['s1']);
    vi.advanceTimersByTime(1);
    expect(shownIds()).toEqual([]);
  });

  it('stays hidden until every field editing the skill has let go', () => {
    skillComparisons.record('s1', 'Expense reports', close);
    skillComparisons.beginEditing('s1', 'header');
    skillComparisons.beginEditing('s1', 'use_for');
    skillComparisons.endEditing('s1', 'header');
    expect(shownIds()).toEqual([]);
    skillComparisons.endEditing('s1', 'use_for');
    expect(shownIds()).toEqual(['s1']);
  });

  it('restarts the clock when a later save replaces the comparison', () => {
    skillComparisons.record('s1', 'Expense reports', close);
    vi.advanceTimersByTime(SHOW_MS - 1);
    skillComparisons.record('s1', 'Expense reports', { ...close, closest: [...close.closest] });
    vi.advanceTimersByTime(SHOW_MS - 1);
    expect(shownIds()).toEqual(['s1']);
  });

  it('leaves the comparison when a save returns none, and clears it when one finds nothing', () => {
    skillComparisons.record('s1', 'Expense reports', close);
    skillComparisons.record('s1', 'Expense reports', null);
    expect(shownIds()).toEqual(['s1']);

    skillComparisons.record('s1', 'Expense reports', { closest: [], unavailable: null });
    expect(shownIds()).toEqual([]);
  });

  it('shows a comparison that could not run, with its reason', () => {
    skillComparisons.record('s1', 'Expense reports', { closest: [], unavailable: 'the model is not loaded' });
    expect(skillComparisons.shown[0]?.comparison.unavailable).toBe('the model is not loaded');
  });

  it('dismisses one skill without touching another', () => {
    skillComparisons.record('s1', 'Expense reports', close);
    skillComparisons.record('s2', 'Expense reports', close);
    skillComparisons.dismiss('s1');
    expect(shownIds()).toEqual(['s2']);
  });
});
