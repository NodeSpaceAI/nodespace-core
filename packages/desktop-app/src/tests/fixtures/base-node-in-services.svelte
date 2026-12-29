<!-- A BaseNode inside the NodeServiceContext, so its @-autocomplete searches like a node in a viewer. -->
<script lang="ts">
  import NodeServiceContext from '$lib/contexts/node-service-context.svelte';
  import BaseNode from '$lib/design/components/base-node.svelte';

  let { nodeId, content }: { nodeId: string; content: string } = $props();
</script>

<NodeServiceContext>
  <BaseNode {nodeId} {content} />
</NodeServiceContext>
