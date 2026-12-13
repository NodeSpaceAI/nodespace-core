<!--
  NodeSurface - the node component of every core node type.

  One component serves text, header, task, issue, checkbox, quote-block, ordered-list,
  code-block, date, person, query, table and horizontal-line, so a row keeps the same
  BaseNode and the same textarea when its node's type changes (typing `# ` or `- [ ] `,
  a slash command). The textarea's native undo history and an IME composition in
  progress survive the change ([An explicit edit session owns a focused node's draft and
  caret](nodespace://502f49b8-b2ec-43a5-b939-86051b5ba5bc)).

  The type chooses the chrome around the editor through its adapter
  (node-surface-adapters.svelte.ts): the wrapper's classes, the props BaseNode gets, the
  callback transforms, and the extras beside the editor. The wrapper element and BaseNode
  never change position in this template; extras are `{#if}` siblings.
-->
<script lang="ts">
  import { getContext, onDestroy } from 'svelte';
  import BaseNode from './base-node.svelte';
  import CodeBlockExtras from './code-block-extras.svelte';
  import CodeBlockView from './code-block-view.svelte';
  import TableExtras from './table-extras.svelte';
  import TableView from './table-view.svelte';
  import Icon from '$lib/design/icons/icon.svelte';
  import type { NodeCallbackProps } from './node-row-types';
  import { rowNodeFor } from './row-node.svelte';
  import { createSurfaceAdapter } from './node-surface-adapters.svelte';
  import { getNavigationService } from '$lib/services/navigation-service';
  import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';
  import './node-surface.css';

  let {
    nodeId,
    autoFocus = false,
    ...callbacks
  }: {
    nodeId: string;
    autoFocus?: boolean;
  } & NodeCallbackProps = $props();

  // The pane this node is in (set by PaneContent), for the open button of a task or query.
  const sourcePaneId = getContext<string>('paneId') ?? DEFAULT_PANE_ID;

  const row = rowNodeFor(() => nodeId);
  const nodeType = $derived(row.nodeType);

  // One adapter per type, replaced when the type changes. It reads the row lazily.
  const adapter = $derived.by(() =>
    createSurfaceAdapter(nodeType, { nodeId, row, callbacks: () => callbacks })
  );

  let wrapperElement = $state<HTMLDivElement | undefined>(undefined);

  // Only a type that reports conversions forwards them to the row's owner.
  const onNodeTypeChanged = $derived(
    adapter.reportsTypeChanges ? callbacks.onNodeTypeChanged : undefined
  );
  const onSlashCommandSelected = $derived(
    adapter.reportsTypeChanges ? callbacks.onSlashCommandSelected : undefined
  );

  onDestroy(() => adapter.destroy());

  /** Open a task or query in the other pane (or a new tab with a modifier). */
  async function handleOpenClick(event: MouseEvent) {
    event.preventDefault();
    event.stopPropagation();
    const navigationService = getNavigationService();
    if (event.metaKey || event.ctrlKey) {
      await navigationService.navigateToNode(nodeId, true, sourcePaneId);
    } else {
      await navigationService.navigateToNodeInOtherPane(nodeId, sourcePaneId);
    }
  }
</script>

{#snippet codeView()}
  {#if adapter.code}<CodeBlockView code={adapter.code} />{/if}
{/snippet}

{#snippet tableView()}
  {#if adapter.table}<TableView content={row.content} table={adapter.table} />{/if}
{/snippet}

<div
  bind:this={wrapperElement}
  class={adapter.wrapperClass}
  role={adapter.role}
  aria-label={adapter.ariaLabel}
  data-node-type={adapter.dataNodeType}
  onkeydown={(event) => adapter.onKeydown(event)}
  onmousemove={() => adapter.onMouseMove()}
>
  {#if adapter.extras === 'date'}
    <div class="date-icon">
      <Icon name="calendar" size={16} color="hsl(var(--muted-foreground))" />
    </div>
  {/if}

  <BaseNode
    {nodeId}
    nodeType={row.nodeType}
    {autoFocus}
    content={adapter.content}
    displayContent={adapter.displayContent}
    children={row.children}
    editableConfig={adapter.editableConfig}
    metadata={adapter.metadata}
    readonly={adapter.readonly}
    displayContentIsPlaceholder={adapter.displayContentIsPlaceholder}
    customViewContent={adapter.view === 'code'
      ? codeView
      : adapter.view === 'table'
        ? tableView
        : undefined}
    onCreateNewNode={(detail) => adapter.onCreateNewNode(detail)}
    onIndentNode={callbacks.onIndentNode}
    onOutdentNode={callbacks.onOutdentNode}
    onNavigateArrow={callbacks.onNavigateArrow}
    onContentChanged={(detail) => adapter.onContentChanged(detail)}
    {onNodeTypeChanged}
    {onSlashCommandSelected}
    onIconClick={adapter.onIconClick}
    onCombineWithPrevious={callbacks.onCombineWithPrevious}
    onDeleteNode={callbacks.onDeleteNode}
  />

  {#if adapter.extras === 'code' && adapter.code}
    <CodeBlockExtras
      code={adapter.code}
      {nodeId}
      wrapper={() => wrapperElement}
      onContentChanged={(detail) => callbacks.onContentChanged?.(detail)}
    />
  {:else if adapter.extras === 'table' && adapter.table}
    <TableExtras {nodeId} table={adapter.table} wrapper={() => wrapperElement} />
  {:else if adapter.extras === 'task'}
    <button
      class="task-open-button"
      onclick={handleOpenClick}
      type="button"
      aria-label="Open task in dedicated viewer pane (Cmd+Click for new tab in same pane)"
      title="Open task in viewer"
    >
      open
    </button>
  {:else if adapter.extras === 'query'}
    <button
      class="query-open-button"
      onclick={handleOpenClick}
      type="button"
      aria-label="Open query in dedicated viewer pane (Cmd+Click for new tab in same pane)"
      title="Open query in viewer"
    >
      open
    </button>
  {/if}
</div>
