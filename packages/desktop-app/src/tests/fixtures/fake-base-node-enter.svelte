<!--
  BaseNode stand-in for tests that press Enter in a row of a real viewer or node surface.
  The real BaseNode's editor needs a browser; this keeps the parts the tests read: the view
  text a node shows (`displayContent`, else `content`), and Enter, which calls
  `onCreateNewNode` for its own node with what is in its textarea (nothing when it is empty).
-->
<script lang="ts">
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';

  let {
    nodeId,
    nodeType = 'text',
    content = '',
    displayContent,
    onCreateNewNode
  }: {
    nodeId: string;
    nodeType?: string;
    content?: string;
    displayContent?: string;
  } & NodeCallbackProps = $props();

  let typed = $derived(content);
</script>

<div data-testid="fake-row" data-node-id={nodeId}>{content}</div>
<div data-testid="fake-view">{displayContent ?? content}</div>
<textarea
  data-testid="fake-textarea"
  value={typed}
  oninput={(e) => (typed = e.currentTarget.value)}
></textarea>
<button
  type="button"
  data-testid="press-enter"
  data-node-id={nodeId}
  onclick={() =>
    onCreateNewNode?.({
      afterNodeId: nodeId,
      nodeType,
      currentContent: typed === '' ? undefined : typed
    })}
>
  Enter
</button>
