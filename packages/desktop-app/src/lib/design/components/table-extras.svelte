<!--
  TableExtras - gives a table's editor the height of its rendered view while it is being
  edited, so the row does not jump between the two. Renders nothing.
-->
<script lang="ts">
  import { tick } from 'svelte';
  import { focusManager } from '$lib/services/focus-manager.svelte';
  import type { TableState } from './table-state.svelte';

  let {
    nodeId,
    table,
    wrapper
  }: {
    nodeId: string;
    table: TableState;
    wrapper: () => HTMLElement | undefined;
  } = $props();

  const isEditing = $derived(focusManager.editingNodeId === nodeId);

  $effect(() => {
    if (isEditing && table.viewHeight > 0) {
      tick().then(() => {
        const textarea = wrapper()?.querySelector<HTMLTextAreaElement>('textarea');
        if (textarea) {
          textarea.style.height = `${table.viewHeight}px`;
        }
      });
    }
  });
</script>
