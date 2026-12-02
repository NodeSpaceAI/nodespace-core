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

  // Props
  let {
    nodeId,
    autoFocus = false,
    content = '',
    nodeType = 'text',
    children = [],
    ...callbacks
  }: {
    nodeId: string;
    autoFocus?: boolean;
    content?: string;
    nodeType?: string;
    children?: string[];
  } & NodeCallbackProps = $props();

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
