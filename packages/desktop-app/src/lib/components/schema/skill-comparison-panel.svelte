<!--
  SkillComparisonPanel — the skills closest to a skill, as its last save that
  asked returned them (skillComparisons). It lists each by name, which opens it
  in the other pane, with what it is for and not for, most similar first. No
  score is shown: the similarity orders the list and is not a pass mark. When
  the comparison could not run, it says why. It stays until dismissed or until
  a later save replaces it, and never blocks or changes a save. It is hidden
  while the skill's name, use_for or not_for is being edited, so nothing shows
  while the user is still typing; when they leave the field it shows the
  latest save's list
  ([Saving a skill returns its closest skills for review](nodespace://6b18516f-3b82-4989-99d8-c0470d431f04)).

  Props:
  - nodeId: the skill whose comparison to show
-->
<script lang="ts">
  import { Alert, AlertDescription, AlertTitle } from '$lib/components/ui/alert';
  import { Button } from '$lib/components/ui/button';
  import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
  import { getNavigationService } from '$lib/services/navigation-service';
  import CopyIcon from '@lucide/svelte/icons/copy';

  let { nodeId }: { nodeId: string } = $props();

  const comparison = $derived(skillComparisons.get(nodeId));

  function open(skillId: string) {
    getNavigationService().navigateToNodeInOtherPane(skillId);
  }
</script>

{#if comparison && !skillComparisons.isEditing(nodeId) && (comparison.closest.length > 0 || comparison.unavailable)}
  <!-- It sits in the viewer's capped form area under the form, so it takes the
       height left there and scrolls a long list inside itself. -->
  <Alert
    variant="warning"
    class="mt-3 min-h-0 shrink overflow-y-auto"
    data-testid="skill-comparison"
  >
    <CopyIcon class="h-4 w-4" />
    {#if comparison.unavailable}
      <AlertDescription class="skill-comparison-message">
        The comparison with other skills could not run: {comparison.unavailable}
      </AlertDescription>
    {:else}
      <AlertTitle>Skills close to this one</AlertTitle>
      <AlertDescription class="skill-comparison-message">
        Check that each one is for something different from this skill.
      </AlertDescription>
      <!-- AlertDescription renders a <p>, which cannot hold a list, so the
           list is its sibling. -->
      <ul class="mb-2 space-y-2" data-testid="skill-comparison-list">
        {#each comparison.closest as skill (skill.id)}
          <li class="text-sm">
            <button
              type="button"
              class="font-medium underline underline-offset-2"
              onclick={() => open(skill.id)}
            >
              {skill.name}
            </button>
            <div class="text-muted-foreground">For: {skill.useFor}</div>
            {#if skill.notFor}
              <div class="text-muted-foreground">Not for: {skill.notFor}</div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
    <div class="flex gap-2">
      <Button
        type="button"
        size="sm"
        variant="ghost"
        onclick={() => skillComparisons.dismiss(nodeId)}
      >
        Dismiss
      </Button>
    </div>
  </Alert>
{/if}

<style>
  /* `class` on <AlertDescription> is forwarded to that component's own
     element, so the compiler can't see the usage here. */
  :global(.skill-comparison-message) {
    margin: 0 0 0.5rem 0;
  }
</style>
