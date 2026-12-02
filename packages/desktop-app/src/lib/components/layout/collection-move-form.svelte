<!--
  CollectionMoveForm - the choice list and buttons of CollectionMoveDialog.
-->
<script lang="ts">
  import { untrack } from 'svelte';
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';

  interface Props {
    targets: { id: string; name: string }[];
    onMove: (_parentId: string) => void;
    onCancel: () => void;
  }

  let { targets, onMove, onCancel }: Props = $props();

  let selectedId = $state(untrack(() => targets[0]?.id ?? ''));

  function confirm() {
    if (!selectedId) return;
    onMove(selectedId);
  }
</script>

<div class="grid gap-2">
  <label class="text-muted-foreground text-sm font-medium" for="collection-move-target">
    Move into
  </label>
  <select
    id="collection-move-target"
    class="collection-move-select"
    value={selectedId}
    onchange={(event) => (selectedId = event.currentTarget.value)}
    disabled={targets.length === 0}
  >
    {#each targets as target (target.id)}
      <option value={target.id} selected={target.id === selectedId}>{target.name}</option>
    {/each}
  </select>
  {#if targets.length === 0}
    <p class="text-muted-foreground text-sm">There is no other collection it can go into.</p>
  {/if}
</div>

<Dialog.Footer>
  <Button variant="ghost" onclick={onCancel}>Cancel</Button>
  <Button variant="default" disabled={!selectedId} onclick={confirm}>Move</Button>
</Dialog.Footer>

<style>
  .collection-move-select {
    width: 100%;
    height: 2.25rem;
    padding: 0 0.5rem;
    border: 1px solid hsl(var(--border));
    border-radius: 0.375rem;
    background: hsl(var(--background));
    color: hsl(var(--foreground));
    font-size: 0.875rem;
  }

  /* Painted only: a focus style may change colour, never the space or the edge. */
  .collection-move-select:focus-visible {
    outline: none;
    border-color: hsl(var(--ring));
  }
</style>
