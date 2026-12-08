<!-- A BaseNode shown in a viewer's comments view, as a node row in a viewer is. -->
<script lang="ts">
  import BaseNode from '$lib/design/components/base-node.svelte';
  import { setCommentsView } from '$lib/contexts/comments-view-context';

  let {
    nodeId,
    content,
    rootId,
    paneId
  }: { nodeId: string; content: string; rootId: string; paneId: string } = $props();

  // svelte-ignore state_referenced_locally
  setCommentsView({ rootId, paneId });
</script>

<BaseNode {nodeId} {content} />
