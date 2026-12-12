<!--
  AcpLaunchProject - the project an ACP chat's first session runs in, chosen
  before that session starts. The start stores it as the chat's project, so
  every later session of the chat runs in the same checkout; a chat started
  with no project runs in a private folder of its own.

  An internal helper of AiChatAcpNodeViewer, so it carries no *Node/*Viewer/*View
  suffix.
-->

<script lang="ts">
  import { onMount } from 'svelte';
  import ProjectFolderFields from '$lib/components/agent/project-folder-fields.svelte';
  import { loadSoftwareProjects } from '$lib/services/software-projects';
  import type { AcpLaunchChoice } from '$lib/types/acp-session';
  import type { SoftwareProjectNode } from '$lib/types/software-project-node';
  import { createLogger } from '$lib/utils/logger';

  const log = createLogger('AcpLaunchProject');

  let {
    onchoose,
    disabled = false
  }: {
    onchoose: (_choice: AcpLaunchChoice) => void;
    disabled?: boolean;
  } = $props();

  let projects = $state<SoftwareProjectNode[]>([]);
  let projectId = $state('');
  let folder = $state('');

  const selected = $derived(projects.find((project) => project.id === projectId) ?? null);

  // The folder is sent only when it is new or changed: the daemon then checks
  // it and stores it on the project for this machine.
  function report(): void {
    const named = folder.trim();
    onchoose({
      projectId: selected?.id ?? null,
      folder: selected && named !== (selected.checkoutPath ?? '') ? named : null,
      ready: !selected || named !== ''
    });
  }

  onMount(async () => {
    try {
      projects = await loadSoftwareProjects();
    } catch (e) {
      log.warn('Failed to load projects', e);
    }
  });
</script>

<div class="acp-launch-project" role="group" aria-label="Where the session runs">
  <ProjectFolderFields
    {projects}
    bind:projectId
    bind:folder
    {disabled}
    idPrefix="acp"
    onchange={report}
  />
</div>

<style>
  .acp-launch-project {
    display: flex;
    flex-direction: column;
    gap: 0.75rem;
    padding: 0.75rem 1rem;
    border-bottom: 1px solid hsl(var(--border));
  }
</style>
