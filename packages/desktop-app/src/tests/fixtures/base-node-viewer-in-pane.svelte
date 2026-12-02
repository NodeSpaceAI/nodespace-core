<!-- BaseNodeViewer in a given pane, the way PaneContent mounts it: paneId comes from context. -->
<script lang="ts">
  import { setContext } from 'svelte';
  import NodeServiceContext from '$lib/contexts/node-service-context.svelte';
  import BaseNodeViewer from '$lib/design/components/base-node-viewer.svelte';

  let { nodeId, paneId }: { nodeId: string; paneId: string } = $props();

  // The pane never changes for a mounted viewer, as in PaneContent.
  // svelte-ignore state_referenced_locally
  setContext('paneId', paneId);
</script>

<NodeServiceContext>
  <BaseNodeViewer {nodeId} />
</NodeServiceContext>
