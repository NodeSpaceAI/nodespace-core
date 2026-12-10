/**
 * The skills closest to each skill saved in this session, as the save that
 * asked for them returned them, for the toast that lists them
 * ([Saving a skill returns its closest skills for review](nodespace://6b18516f-3b82-4989-99d8-c0470d431f04)).
 *
 * A save that returns a comparison replaces the one held for its skill; one
 * that finds no close skill and has nothing to report clears it, and a save
 * that returns none (it changed nothing a skill is found by) leaves it. A
 * comparison is shown for SHOW_MS, then dismissed, unless the user dismisses
 * it first. It is advisory: nothing here blocks or changes a save.
 *
 * Saves are compared as they persist, which can be while the user is still
 * typing, so the store also knows which skills are being edited: a skill
 * whose name, `use_for` or `not_for` field has focus somewhere (reported
 * through beginEditing and endEditing), or whose row in an outline is the
 * node being edited (focusManager.editingNodeId). Its toast is hidden while
 * that lasts and shown, for a full SHOW_MS, once editing ends.
 */

import type { SkillComparison } from '$lib/services/adapter-core';
import { focusManager } from '$lib/services/focus-manager.svelte';

/** How long a toast stays once shown, long enough to read the names and pick one. */
export const SHOW_MS = 10_000;

/**
 * How often a hidden toast checks whether its skill's row is still being
 * edited. A row reports no end of editing to this store: its text box can
 * unmount without a blur, so focusManager is read instead.
 */
const EDIT_CHECK_MS = 250;

export interface ShownComparison {
  nodeId: string;
  /** The saved skill's name as that save wrote it, so showing it reads no node. */
  skillName: string;
  comparison: SkillComparison;
}

class SkillComparisons {
  private byNode = $state<Record<string, Omit<ShownComparison, 'nodeId'>>>({});
  /** Per node, the fields being edited, each keyed by who reported it. */
  private editingKeys = $state<Record<string, string[]>>({});
  private timers = new Map<string, ReturnType<typeof setTimeout>>();

  /** The comparisons to show: held, and their skill not being edited, oldest first. */
  get shown(): ShownComparison[] {
    return Object.entries(this.byNode)
      .filter(([nodeId]) => !this.isEditing(nodeId))
      .map(([nodeId, held]) => ({ nodeId, ...held }));
  }

  /**
   * Hold what a save of the skill named `skillName` returned; `null` or
   * `undefined` (no comparison) leaves the held one.
   */
  record(nodeId: string, skillName: string, comparison: SkillComparison | null | undefined): void {
    if (!comparison) return;
    if (comparison.closest.length === 0 && !comparison.unavailable) {
      this.dismiss(nodeId);
      return;
    }
    this.byNode[nodeId] = { skillName, comparison };
    this.schedule(nodeId);
  }

  dismiss(nodeId: string): void {
    this.stopTimer(nodeId);
    delete this.byNode[nodeId];
  }

  /** A field of the node that a skill is found by took focus; `key` names that field and its view. */
  beginEditing(nodeId: string, key: string): void {
    const keys = this.editingKeys[nodeId] ?? [];
    if (!keys.includes(key)) this.editingKeys[nodeId] = [...keys, key];
    this.stopTimer(nodeId);
  }

  /** The field `key` named lost focus, or its view went away. */
  endEditing(nodeId: string, key: string): void {
    const keys = (this.editingKeys[nodeId] ?? []).filter((k) => k !== key);
    if (keys.length > 0) {
      this.editingKeys[nodeId] = keys;
      return;
    }
    delete this.editingKeys[nodeId];
    if (this.byNode[nodeId]) this.schedule(nodeId);
  }

  /** Whether the user is editing the node's name, `use_for` or `not_for`, or its outline row. */
  isEditing(nodeId: string): boolean {
    return (this.editingKeys[nodeId]?.length ?? 0) > 0 || focusManager.editingNodeId === nodeId;
  }

  clear(): void {
    for (const timer of this.timers.values()) clearTimeout(timer);
    this.timers.clear();
    this.byNode = {};
    this.editingKeys = {};
  }

  /**
   * Dismiss the comparison SHOW_MS after it is shown. While its skill is
   * being edited it is not shown, so check again shortly instead; a field
   * that reports its end of editing reschedules at once.
   */
  private schedule(nodeId: string): void {
    this.stopTimer(nodeId);
    const editing = this.isEditing(nodeId);
    this.timers.set(
      nodeId,
      editing
        ? setTimeout(() => this.schedule(nodeId), EDIT_CHECK_MS)
        : setTimeout(() => this.dismiss(nodeId), SHOW_MS)
    );
  }

  private stopTimer(nodeId: string): void {
    const timer = this.timers.get(nodeId);
    if (timer === undefined) return;
    clearTimeout(timer);
    this.timers.delete(nodeId);
  }
}

export const skillComparisons = new SkillComparisons();
