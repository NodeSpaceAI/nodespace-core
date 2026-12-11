<!--
  Database backups.

  Where the backups the upgrade runner took of a database are, and a way to
  delete one. The newest, the copy from before the latest upgrade, is kept:
  it may be the only copy of the database from before an upgrade, so it has
  no Delete. A deletion is confirmed first, since it cannot be undone. The
  parent keys it by database, so another database gets a fresh list.
-->
<script lang="ts">
  import { onMount } from 'svelte';
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import {
    deleteDatabaseBackup,
    listDatabaseBackups,
    type DatabaseBackup,
    type DatabaseBackups
  } from '$lib/services/database-upgrade';
  import { createLogger } from '$lib/utils/logger';

  let { databaseId }: { databaseId: string | null } = $props();

  const log = createLogger('DatabaseBackups');

  let listing = $state<DatabaseBackups | null>(null);
  let error = $state<string | null>(null);
  let deleteTarget = $state<DatabaseBackup | null>(null);
  let deleteDialogOpen = $state(false);
  let deleting = $state(false);

  async function load(id: string | null) {
    error = null;
    try {
      listing = await listDatabaseBackups(id);
    } catch (err) {
      listing = null;
      error = err instanceof Error ? err.message : String(err);
      log.warn('Failed to list database backups', err);
    }
  }

  // Loaded once per database: the parent remounts this for another one.
  onMount(() => {
    load(databaseId);
  });

  function startDelete(backup: DatabaseBackup) {
    deleteTarget = backup;
    deleteDialogOpen = true;
  }

  async function confirmDelete() {
    if (!deleteTarget) return;
    deleting = true;
    error = null;
    try {
      await deleteDatabaseBackup(databaseId, deleteTarget.name);
      deleteDialogOpen = false;
      await load(databaseId);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
      deleteDialogOpen = false;
      log.error('Failed to delete a database backup', err);
    } finally {
      deleting = false;
    }
  }

  function formatSize(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
  }

  function formatDate(iso: string): string {
    const date = new Date(iso);
    return Number.isNaN(date.getTime()) ? iso : date.toLocaleString();
  }
</script>

<section class="mt-8" aria-labelledby="database-backups-heading">
  <h3 id="database-backups-heading" class="text-foreground mb-1 text-base font-semibold">
    Backups
  </h3>
  <p class="text-muted-foreground mb-3 text-sm leading-relaxed">
    Before NodeSpace updates this database to a new version, it keeps a copy of the old one here.
    The copy from before the latest update is always kept.
  </p>

  {#if listing}
    <div class="text-muted-foreground mb-3 break-all font-mono text-xs" data-testid="backups-folder">
      {listing.folder}
    </div>
  {/if}

  {#if error}
    <div
      class="border-destructive/40 bg-destructive/10 text-destructive mb-3 rounded-[var(--radius)] border px-3 py-2 text-sm"
      role="alert"
    >
      {error}
    </div>
  {/if}

  {#if listing && listing.backups.length === 0}
    <div class="text-muted-foreground text-sm">No backups yet.</div>
  {:else if listing}
    <div class="flex flex-col gap-2">
      {#each listing.backups as backup (backup.name)}
        <div
          class="border-border bg-muted/40 flex items-start justify-between gap-4 rounded-[var(--radius)] border p-3"
        >
          <div class="min-w-0 flex-1">
            <div class="text-foreground text-sm font-medium">
              {formatDate(backup.takenAt)}
              {#if backup.latest}
                <span
                  class="text-muted-foreground bg-muted ml-2 rounded px-1.5 py-0.5 text-xs"
                  title="The copy from before the latest update is kept"
                >
                  kept
                </span>
              {/if}
            </div>
            <div class="text-muted-foreground mt-1 break-all font-mono text-xs">{backup.path}</div>
            <div class="text-muted-foreground mt-1 text-xs">
              {formatSize(backup.sizeBytes)}{backup.level !== null
                ? ` · level ${backup.level}`
                : ''}
            </div>
          </div>
          {#if !backup.latest}
            <Button variant="ghost" size="sm" onclick={() => startDelete(backup)}>Delete</Button>
          {/if}
        </div>
      {/each}
    </div>
  {/if}
</section>

<Dialog.Root bind:open={deleteDialogOpen}>
  <Dialog.Content class="sm:max-w-md">
    <Dialog.Header>
      <Dialog.Title>Delete backup</Dialog.Title>
      <Dialog.Description>
        Delete the backup from <strong>{deleteTarget ? formatDate(deleteTarget.takenAt) : ''}</strong>?
        Its files are removed from this computer and cannot be recovered.
      </Dialog.Description>
    </Dialog.Header>
    <Dialog.Footer>
      <Button variant="ghost" disabled={deleting} onclick={() => (deleteDialogOpen = false)}>
        Cancel
      </Button>
      <Button variant="destructive" disabled={deleting} onclick={confirmDelete}>
        {deleting ? 'Deleting…' : 'Delete'}
      </Button>
    </Dialog.Footer>
  </Dialog.Content>
</Dialog.Root>
