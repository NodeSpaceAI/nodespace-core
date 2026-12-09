<!--
  HorizontalLineNode - Wraps BaseNode with horizontal rule display

  Responsibilities:
  - Displays a styled horizontal rule in view mode
  - Shows raw --- content in edit mode
  - Leaf node - cannot have children, does not accept content merges
  - Forwards all events to BaseNode
-->

<script lang="ts">
  import BaseNode from './base-node.svelte';
  import { focusManager } from '$lib/services/focus-manager.svelte';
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

  // HR nodes are single-line, merges into them are refused by the plugin's acceptsContentMerge: false
  const editableConfig = { allowMultiline: false };

  // Check if this node is being edited
  let isEditing = $derived(focusManager.editingNodeId === nodeId);

  // Metadata - disable markdown processing
  let hrMetadata = $derived({
    disableMarkdown: true
  });

  // Display content: empty in view mode (we render the <hr> via CSS)
  // In edit mode BaseNode shows the raw content
  let displayContent = $derived(isEditing ? content : '');
</script>

<div class="horizontal-line-node-wrapper" class:viewing={!isEditing}>
  <BaseNode
    {nodeId}
    {nodeType}
    {autoFocus}
    {content}
    {displayContent}
    {children}
    {editableConfig}
    metadata={hrMetadata}
    {...callbacks}
  />
</div>

<style>
  .horizontal-line-node-wrapper {
    position: relative;
  }

  /* In view mode, show a horizontal rule via CSS on the content area */
  .horizontal-line-node-wrapper.viewing :global(.node__content) {
    color: transparent;
    position: relative;
    min-height: 1.5rem;
    user-select: none;
  }

  .horizontal-line-node-wrapper.viewing :global(.node__content)::after {
    content: '';
    position: absolute;
    left: 0;
    right: 0;
    top: 50%;
    height: 1px;
    background: hsl(var(--border));
    pointer-events: none;
  }
</style>
