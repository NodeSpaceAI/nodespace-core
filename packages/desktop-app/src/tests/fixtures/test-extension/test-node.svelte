<!-- Fixture node component for the fixture's node type. Renders the node's id and its content from the store. -->
<script lang="ts">
  import { onMount } from 'svelte';
  import type { NodeComponentProps } from '@nodespace/extension-api';
  import { nodes } from '@nodespace/extension-api';
  import { countMount } from './flags.svelte';

  // A node component is given the node's id and reads the node from the store by it
  let { nodeId }: NodeComponentProps = $props();
  const content = $derived(nodes.getNode(nodeId)?.content ?? '');

  onMount(() => countMount('node'));
</script>

<div data-testid="test-node" data-node-id={nodeId}>{content}</div>
