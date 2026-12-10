<!--
  SkillComparisonToast — after a save of a skill that returned close skills,
  a toast naming them, each a link that opens it in the other pane, most
  similar first. No score or description is shown: the names are for the
  user to look at, and the similarity only orders them. When the comparison
  could not run, it says why. Built as ConflictToast is; the store
  (skillComparisons) decides what shows, hides it while the skill's name,
  use_for or not_for is being typed, and dismisses it after SHOW_MS
  ([Saving a skill returns its closest skills for review](nodespace://6b18516f-3b82-4989-99d8-c0470d431f04)).
-->
<script lang="ts">
  import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
  import { getNavigationService } from '$lib/services/navigation-service';

  function open(skillId: string): void {
    getNavigationService().navigateToNodeInOtherPane(skillId);
  }
</script>

{#each skillComparisons.shown as { nodeId, skillName, comparison } (nodeId)}
  <div class="skill-comparison-toast" role="status" data-testid="skill-comparison-toast">
    <span class="skill-comparison-toast-icon" aria-hidden="true">⚠️</span>
    <div class="skill-comparison-toast-message">
      {#if comparison.unavailable}
        Could not compare “{skillName || 'this skill'}” with other skills: {comparison.unavailable}
      {:else}
        <span>Skills close to “{skillName || 'this skill'}”:</span>
        <ul class="skill-comparison-toast-list">
          {#each comparison.closest as skill (skill.id)}
            <li>
              <button type="button" class="skill-comparison-toast-link" onclick={() => open(skill.id)}>
                {skill.name}
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </div>
    <button
      class="skill-comparison-toast-dismiss"
      onclick={() => skillComparisons.dismiss(nodeId)}
      aria-label="Dismiss notification"
    >
      ×
    </button>
  </div>
{/each}

<style>
  .skill-comparison-toast {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    max-width: 360px;
    padding: 10px 14px;
    background-color: hsl(var(--popover));
    color: hsl(var(--popover-foreground));
    border: 1px solid hsl(var(--warning));
    border-radius: 6px;
    font-size: 13px;
    pointer-events: all;
  }

  .skill-comparison-toast-icon {
    color: hsl(var(--warning));
    flex-shrink: 0;
    font-size: 14px;
  }

  .skill-comparison-toast-message {
    flex: 1;
    min-width: 0;
  }

  .skill-comparison-toast-list {
    margin: 4px 0 0;
    padding: 0;
    list-style: none;
  }

  .skill-comparison-toast-link {
    background: none;
    border: none;
    padding: 0;
    color: inherit;
    font: inherit;
    text-align: left;
    text-decoration: underline;
    text-underline-offset: 2px;
    cursor: pointer;
  }

  .skill-comparison-toast-dismiss {
    background: none;
    border: none;
    color: hsl(var(--muted-foreground));
    cursor: pointer;
    font-size: 18px;
    line-height: 1;
    padding: 0 2px;
    flex-shrink: 0;
  }

  .skill-comparison-toast-dismiss:hover {
    color: hsl(var(--foreground));
  }
</style>
