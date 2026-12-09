<!--
  TextNode - Wraps BaseNode for text content editing

  Individual text node component that provides smart multiline behavior
  based on header level:
  - Headers (h1-h6): Single-line only for semantic integrity
  - Regular text: Multi-line with Shift+Enter support
-->

<script lang="ts">
  import BaseNode from '$lib/design/components/base-node.svelte';
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';
  import { rowNodeFor } from '$lib/design/components/row-node.svelte';

  // Props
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

  // Text nodes always allow multiline editing
  const editableConfig = {
    allowMultiline: true
  };
</script>

<BaseNode
  {nodeId}
  {nodeType}
  {autoFocus}
  {content}
  {children}
  {editableConfig}
  {...callbacks}
/>
