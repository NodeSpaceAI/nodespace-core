<!--
  AiChatAcpLiveViewer - the ACP chat viewer as the app opens it: given the
  chat's live session from the daemon (AcpLiveSession), so the viewer shows
  the running session and its controls start, reopen, prompt, stop and end
  it. The session keeps running when the viewer closes.
-->

<script lang="ts">
  import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
  import { AcpLiveSession } from '$lib/services/acp-live-session.svelte';
  import type { AiChatAcpNode } from '$lib/types/ai-chat-node';
  import AiChatAcpNodeViewer from './ai-chat-acp-node-viewer.svelte';

  let { nodeId }: { nodeId: string } = $props();

  /** One source per chat: a new node id gets its own. */
  const session = $derived(
    new AcpLiveSession(
      nodeId,
      () => !!(sharedNodeStore.getNode(nodeId) as AiChatAcpNode | undefined)?.sessionId
    )
  );

  $effect(() => {
    const live = session;
    void live.attach();
    return () => live.dispose();
  });
</script>

<AiChatAcpNodeViewer {nodeId} {session} />
