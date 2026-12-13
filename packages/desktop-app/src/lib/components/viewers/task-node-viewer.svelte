<!--
  TaskNodeViewer - Page-level viewer for task nodes with task-specific form

  Features:
  - Wraps BaseNodeViewer for node management
  - BaseNodeViewer automatically loads TaskSchemaForm via plugin registry
  - Direct type-specific property binding (status, priority, dueDate)
  - Type-safe updates via updateTaskNode
  - Follows *NodeViewer pattern (like DateNodeViewer)

  Root cause: the generic schema-driven form has no way to express TaskNode's strongly-typed
  business logic (optimistic apply, immediate persist, OCC conflict handling via
  sharedNodeStore.updateTaskNode).
  Solution: TaskSchemaForm registered in taskNodePlugin, loaded automatically by BaseNodeViewer
-->

<script lang="ts">
  import BaseNodeViewer from '$lib/design/components/base-node-viewer.svelte';
  import TaskAcpChatButton from '$lib/components/chat/task-acp-chat-button.svelte';

  // Props using Svelte 5 runes mode
  // onNodeIdChange provided for future navigation features
  let {
    nodeId
  }: {
    nodeId: string;
    onNodeIdChange?: (_nodeId: string) => void;
  } = $props();

  let chatError = $state('');
</script>

<div class="task-node-viewer">
  <TaskAcpChatButton {nodeId} bind:error={chatError} />
  {#if chatError}
    <p class="chat-error" role="alert">Couldn't start a chat: {chatError}</p>
  {/if}
  <!-- BaseNodeViewer automatically loads TaskSchemaForm from plugin registry -->
  <BaseNodeViewer {nodeId} />
</div>

<style>
  .chat-error {
    margin: 0;
    padding: 0.25rem 1rem 0;
    font-size: 0.8125rem;
    color: hsl(var(--destructive));
  }

  .task-node-viewer {
    display: flex;
    flex-direction: column;
    height: 100%;
  }
</style>
