<!--
  TableView - the view-mode content of a table row: the parsed GFM table, or the source
  as plain text while it is not a complete table. BaseNode renders it in place of its
  markdown view.
-->
<script lang="ts">
  import ViewModeRenderer from './view-mode-renderer.svelte';
  import { parseTable } from './table-markdown';
  import type { TableState } from './table-state.svelte';

  let { content, table }: { content: string; table: TableState } = $props();

  const parsedTable = $derived(parseTable(content));
</script>

{#if parsedTable}
  <table bind:clientHeight={table.viewHeight}>
    <thead>
      <tr>
        {#each parsedTable.headers as header, i}
          <th style="text-align: {parsedTable.alignments[i] || 'left'}">
            <ViewModeRenderer content={header} />
          </th>
        {/each}
      </tr>
    </thead>
    <tbody>
      {#each parsedTable.rows as row}
        <tr>
          {#each row as cell, i}
            <td style="text-align: {parsedTable.alignments[i] || 'left'}">
              <ViewModeRenderer content={cell} />
            </td>
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
{:else}
  <!-- Not (yet) a complete GFM table: show the source as plain text rather than nothing -->
  <ViewModeRenderer {content} disableMarkdown={true} />
{/if}
