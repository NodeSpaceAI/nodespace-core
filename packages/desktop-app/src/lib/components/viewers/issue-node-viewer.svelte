<!--
  IssueNodeViewer - Page-level viewer for issue nodes

  An issue is a task that is development work. Like TaskNodeViewer, this wraps
  BaseNodeViewer, which loads IssueSchemaForm from the plugin registry: the task form
  with the issue's own statuses, its pull request and its commits.
-->

<script lang="ts">
  import BaseNodeViewer from '$lib/design/components/base-node-viewer.svelte';
  import TaskAcpChatButton from '$lib/components/chat/task-acp-chat-button.svelte';

  let {
    nodeId
  }: {
    nodeId: string;
    onNodeIdChange?: (_nodeId: string) => void;
  } = $props();

  let chatError = $state('');
</script>

<div class="issue-node-viewer">
  <TaskAcpChatButton {nodeId} bind:error={chatError} />
  {#if chatError}
    <p class="chat-error" role="alert">Couldn't start a chat: {chatError}</p>
  {/if}
  <BaseNodeViewer {nodeId} />
</div>

<style>
  .chat-error {
    margin: 0;
    padding: 0.25rem 1rem 0;
    font-size: 0.8125rem;
    color: hsl(var(--destructive));
  }

  .issue-node-viewer {
    display: flex;
    flex-direction: column;
    height: 100%;
  }
</style>
