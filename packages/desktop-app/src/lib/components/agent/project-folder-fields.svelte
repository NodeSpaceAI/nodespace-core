<!--
  project-folder-fields — the Project and Folder fields of an agent session's
  start: the software project the session runs in, and that project's folder
  on this machine (ADR-093 §8). Choosing a project fills the folder with the
  one the project already has; the folder is asked for when it has none, and
  the daemon checks and stores a new or changed one before the session starts.
  No project runs the session in a private folder of its own.

  An internal helper of the chat viewers, so it carries no *Node/*Viewer/*View
  suffix.
-->

<script lang="ts">
  import { open as openDialog } from '@tauri-apps/plugin-dialog';
  import type { SoftwareProjectNode } from '$lib/types/software-project-node';
  import { createLogger } from '$lib/utils/logger';

  const log = createLogger('ProjectFolderFields');

  let {
    projects,
    projectId = $bindable(''),
    folder = $bindable(''),
    disabled = false,
    idPrefix,
    onchange
  }: {
    /** The software projects offered; only a software project has a folder. */
    projects: SoftwareProjectNode[];
    /** The chosen project's id; '' for none. */
    projectId?: string;
    /** The folder as the form shows it. */
    folder?: string;
    disabled?: boolean;
    /** Keeps the fields' element ids unique on a page. */
    idPrefix: string;
    /** Called after the user changes the project or the folder. */
    onchange?: () => void;
  } = $props();

  const selected = $derived(projects.find((project) => project.id === projectId) ?? null);
  const storedFolder = $derived(selected?.checkoutPath ?? '');

  function selectProject(id: string): void {
    projectId = id;
    folder = projects.find((project) => project.id === id)?.checkoutPath ?? '';
    onchange?.();
  }

  async function browseForFolder(): Promise<void> {
    try {
      const picked = await openDialog({
        directory: true,
        multiple: false,
        title: 'Choose the project folder',
        defaultPath: folder.trim() || undefined
      });
      if (typeof picked === 'string') {
        folder = picked;
        onchange?.();
      }
    } catch (e) {
      log.warn('Failed to choose a project folder', e);
    }
  }
</script>

<div class="field">
  <label class="field-label" for="{idPrefix}-project-select">Project</label>
  <select
    id="{idPrefix}-project-select"
    class="field-select"
    value={projectId}
    onchange={(event) => selectProject(event.currentTarget.value)}
    {disabled}
  >
    <option value="">No project</option>
    {#each projects as project (project.id)}
      <option value={project.id}>{project.title ?? project.content}</option>
    {/each}
  </select>
  <p class="field-hint">
    {#if selected}
      The session runs in the project's folder on this machine.
    {:else}
      Without a project the session runs in a private folder of its own.
    {/if}
  </p>
</div>

{#if selected}
  <div class="field">
    <label class="field-label" for="{idPrefix}-project-folder">Folder on this machine</label>
    <div class="folder-row">
      <input
        id="{idPrefix}-project-folder"
        class="field-select folder-input"
        type="text"
        placeholder="/path/to/checkout"
        autocomplete="off"
        spellcheck="false"
        value={folder}
        oninput={(event) => {
          folder = event.currentTarget.value;
          onchange?.();
        }}
        {disabled}
      />
      <button class="browse-button" type="button" onclick={browseForFolder} {disabled}>
        Browse…
      </button>
    </div>
    <p class="field-hint">
      {#if storedFolder}
        Remembered for this machine only. Change it here or in the project's properties.
      {:else}
        Where this project's checkout is. It is remembered for this machine only.
      {/if}
    </p>
  </div>
{/if}

<style>
  .field {
    display: flex;
    flex-direction: column;
    gap: 0.375rem;
  }

  .field-label {
    font-size: 0.8125rem;
    font-weight: 500;
    color: hsl(var(--foreground));
  }

  .field-select {
    padding: 0.5rem 0.625rem;
    border: 1px solid hsl(var(--border));
    border-radius: 0.375rem;
    background: hsl(var(--background));
    color: hsl(var(--foreground));
    font-size: 0.8125rem;
    font-family: inherit;
  }

  .field-select:focus {
    outline: none;
    border-color: hsl(var(--ring));
  }

  .field-select:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .field-hint {
    margin: 0;
    font-size: 0.75rem;
    color: hsl(var(--muted-foreground));
  }

  .folder-row {
    display: flex;
    gap: 0.5rem;
  }

  .folder-input {
    flex: 1;
    min-width: 0;
    font-family: ui-monospace, monospace;
  }

  .browse-button {
    flex-shrink: 0;
    padding: 0.5rem 0.75rem;
    border: 1px solid hsl(var(--border));
    border-radius: 0.375rem;
    background: hsl(var(--background));
    color: hsl(var(--foreground));
    font-size: 0.8125rem;
    font-family: inherit;
    cursor: pointer;
  }

  .browse-button:hover:not(:disabled) {
    background: hsl(var(--muted) / 0.5);
  }

  .browse-button:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
</style>
