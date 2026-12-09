<!--
  TableNode - Wraps BaseNode with GFM table rendering

  Responsibilities:
  - Parses GFM markdown table syntax into rendered HTML table
  - Supports column alignment (left, center, right) from delimiter row
  - Shows rendered table in view mode, raw markdown in edit mode
  - Leaf node - cannot have children, does not accept content merges
  - Forwards all events to BaseNode
-->

<script lang="ts">
  import { tick } from 'svelte';
  import BaseNode from './base-node.svelte';
  import ViewModeRenderer from './view-mode-renderer.svelte';
  import { focusManager } from '$lib/services/focus-manager.svelte';
  import { parseTable } from './table-markdown';
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';
  import { rowNodeFor } from '$lib/design/components/row-node.svelte';

  let {
    nodeId,
    autoFocus = false,
    ...callbacks
  }: {
    nodeId: string;
    autoFocus?: boolean;
  } & NodeCallbackProps = $props();

  const row = rowNodeFor(() => nodeId);
  const content = $derived(row.content);
  const nodeType = $derived(row.nodeType);
  const children = $derived(row.children);

  // Table nodes are multiline, merges into them are refused by the plugin's acceptsContentMerge: false
  const editableConfig = { allowMultiline: true };

  // Metadata - disable markdown processing (we render our own HTML)
  let tableMetadata = $derived({
    disableMarkdown: true
  });

  // Check if this node is being edited
  let isEditing = $derived(focusManager.editingNodeId === nodeId);

  // Parse the table reactively
  let parsedTable = $derived(parseTable(content));

  // Pass real content so adjustHeight() has multiline text to measure on edit entry.
  // customViewContent overrides view rendering entirely — raw markdown is never shown.
  let displayContent = $derived(content);

  // Measured height of rendered table — updated reactively via bind:clientHeight
  let tableViewHeight = $state(0);

  // Ref to wrapper div for scoping DOM queries in the $effect
  let wrapperElement = $state<HTMLDivElement | undefined>(undefined);

  // When entering edit mode, apply the last-known table height to the textarea
  // so there is no layout shift. After this, adjustHeight() takes over on each keystroke.
  $effect(() => {
    if (isEditing && tableViewHeight > 0) {
      tick().then(() => {
        const textarea = wrapperElement?.querySelector<HTMLTextAreaElement>('textarea');
        if (textarea) {
          textarea.style.height = `${tableViewHeight}px`;
        }
      });
    }
  });
</script>

{#snippet tableViewContent()}
  {#if parsedTable}
    <table bind:clientHeight={tableViewHeight}>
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
{/snippet}

<div class="table-node-wrapper" bind:this={wrapperElement}>
  <BaseNode
    {nodeId}
    {nodeType}
    {autoFocus}
    {content}
    {displayContent}
    {children}
    {editableConfig}
    metadata={tableMetadata}
    customViewContent={tableViewContent}
    {...callbacks}
  />
</div>

<style>
  .table-node-wrapper {
    width: 100%;
  }

  /* Padding inside view content area to preserve visual spacing */
  .table-node-wrapper :global(.node__content--view) {
    padding-block: 0.25rem;
  }

  table {
    border-collapse: collapse;
    width: 100%;
    font-size: 0.875rem;
    line-height: 1.5;
  }

  th {
    background: hsl(var(--muted));
    font-weight: 600;
    padding: 0.375rem 0.75rem;
    border-bottom: 2px solid hsl(var(--border));
    text-align: left;
  }

  td {
    padding: 0.375rem 0.75rem;
    border-bottom: 1px solid hsl(var(--border));
  }

  /* No outer borders, no vertical lines - clean minimal design */
  tr:last-child td {
    border-bottom: none;
  }
</style>
