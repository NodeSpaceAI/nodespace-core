<!--
  TaskAcpChatButton - starts an ACP chat for a task with a chosen agent.

  A click on an agent makes a new `ai-chat-acp` linked to the task and opens
  it beside the task's page. The chat's sessions all work on that task: the
  daemon reads the link at every start. Why a click opened none is in `error`,
  for the page to show where its layout has room; it is empty otherwise.
-->
<script lang="ts">
  import { onMount } from 'svelte';
  import { Button } from '$lib/components/ui/button';
  import { backendAdapter } from '$lib/services/backend-adapter';
  import { getNavigationService } from '$lib/services/navigation-service';
  import { aiChatsData } from '$lib/stores/ai-chats.svelte';
  import { acpCheckAgents, type AcpAgentAvailability } from '$lib/services/tauri-commands';
  import { createLogger } from '$lib/utils/logger';

  const log = createLogger('TaskAcpChatButton');

  let {
    nodeId,
    class: className = '',
    error = $bindable('')
  }: {
    /** The task the chat is for. */
    nodeId: string;
    class?: string;
    error?: string;
  } = $props();

  let agents = $state<AcpAgentAvailability[]>([]);
  let agentId = $state('');

  const selected = $derived(agents.find((a) => a.agent === agentId) ?? null);
  const ready = $derived(selected !== null && selected.notReady === null);

  onMount(async () => {
    try {
      agents = await acpCheckAgents();
      agentId = (agents.find((a) => a.notReady === null) ?? agents[0])?.agent ?? '';
    } catch (err) {
      log.warn('Failed to check the ACP agents', err);
    }
  });

  async function start() {
    if (!selected) return;
    error = '';
    const task = await backendAdapter.getNode(nodeId);
    const chat = await aiChatsData.createAcpChatForTask(nodeId, selected.agent, task?.content ?? '');
    if (!chat) {
      error = aiChatsData.createError;
      return;
    }
    await getNavigationService().navigateToNodeInOtherPane(chat.id);
  }
</script>

{#if agents.length > 0}
  <div class="task-acp-chat {className}">
    <select
      class="task-acp-agent"
      aria-label="Agent for the chat"
      bind:value={agentId}
      disabled={aiChatsData.createBusy}
    >
      {#each agents as agent (agent.agent)}
        <option value={agent.agent} disabled={agent.notReady !== null}>
          {agent.name}{agent.notReady ? ` (${agent.notReady})` : ''}
        </option>
      {/each}
    </select>
    <Button
      variant="outline"
      size="sm"
      disabled={aiChatsData.createBusy || !ready}
      onclick={start}
    >
      Chat about this task
    </Button>
  </div>
{/if}

<style>
  .task-acp-chat {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.5rem 1rem 0;
  }

  .task-acp-agent {
    font-size: 0.8125rem;
    padding: 0.3125rem 0.5rem;
    border: 1px solid hsl(var(--border));
    border-radius: 0.375rem;
    background: hsl(var(--background));
    color: hsl(var(--foreground));
    cursor: pointer;
    max-width: 14rem;
  }
</style>
