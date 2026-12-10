/**
 * The skills closest to each skill saved in this session, as the save that
 * asked for them returned them, for the skill's form to show
 * ([Saving a skill returns its closest skills for review](nodespace://6b18516f-3b82-4989-99d8-c0470d431f04)).
 *
 * A save that returns a comparison replaces the one held for its skill; a
 * save that returns none (it changed nothing a skill is found by) leaves it.
 * The list stays until the user dismisses it. It is advisory: nothing here
 * blocks or changes a save.
 *
 * Saves are compared as they persist, which can be while the user is still
 * typing, so the store also knows which skills are being edited: a skill
 * whose name, `use_for` or `not_for` field has focus somewhere. Its list is
 * shown only once that focus has left.
 */

import type { SkillComparison } from '$lib/services/adapter-core';

class SkillComparisons {
  private byNode = $state<Record<string, SkillComparison>>({});
  /** Per node, the fields being edited, each keyed by who reported it. */
  private editingKeys = $state<Record<string, string[]>>({});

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

  /** A field of the node that a skill is found by took focus; `key` names that field and its view. */
  beginEditing(nodeId: string, key: string): void {
    const keys = this.editingKeys[nodeId] ?? [];
    if (!keys.includes(key)) this.editingKeys[nodeId] = [...keys, key];
  }

  /** The field `key` named lost focus, or its view went away. */
  endEditing(nodeId: string, key: string): void {
    const keys = (this.editingKeys[nodeId] ?? []).filter((k) => k !== key);
    if (keys.length > 0) this.editingKeys[nodeId] = keys;
    else delete this.editingKeys[nodeId];
  }

  /** Whether the user is editing the node's name, `use_for` or `not_for`. */
  isEditing(nodeId: string): boolean {
    return (this.editingKeys[nodeId]?.length ?? 0) > 0;
  }

  clear(): void {
    this.byNode = {};
    this.editingKeys = {};
  }
}

export const skillComparisons = new SkillComparisons();
