/**
 * The skills closest to each skill saved in this session, as the save that
 * asked for them returned them, for the skill's form to show
 * ([Saving a skill returns its closest skills for review](nodespace://6b18516f-3b82-4989-99d8-c0470d431f04)).
 *
 * A save that returns a comparison replaces the one held for its skill; a
 * save that returns none (it changed nothing a skill is found by) leaves it.
 * The list stays until the user dismisses it. It is advisory: nothing here
 * blocks or changes a save.
 */

import type { SkillComparison } from '$lib/services/adapter-core';

class SkillComparisons {
  private byNode = $state<Record<string, SkillComparison>>({});

  /** The comparison held for a skill, if a save returned one and it was not dismissed. */
  get(nodeId: string): SkillComparison | undefined {
    return this.byNode[nodeId];
  }

  /** Hold what a save returned; `null` or `undefined` (no comparison) leaves the held one. */
  record(nodeId: string, comparison: SkillComparison | null | undefined): void {
    if (!comparison) return;
    this.byNode[nodeId] = comparison;
  }

  dismiss(nodeId: string): void {
    delete this.byNode[nodeId];
  }

  clear(): void {
    this.byNode = {};
  }
}

export const skillComparisons = new SkillComparisons();
