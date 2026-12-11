<!--
  Database upgrade failed.

  Shown in place of the workspace when the active database's upgrade did not
  finish as it was opened while the daemon serves (the default database's
  failure at startup stops the daemon and shows the incompatible-database
  banner instead). Says the same as that banner: whether the data is as it
  was, the plain reason and where the backup is, and offers to try again or
  to copy a report for getting help, and lists the other databases to open
  meanwhile.
-->
<script lang="ts">
  import { Button } from '$lib/components/ui/button';
  import {
    upgradeFailureDetail,
    upgradeFailureHeadline,
    type DatabaseUpgradeFailure
  } from '$lib/services/database-upgrade';
  import { databaseStore } from '$lib/stores/database.svelte';
  import { createLogger } from '$lib/utils/logger';

  let { failed }: { failed: DatabaseUpgradeFailure } = $props();

  const log = createLogger('DatabaseUpgradeFailed');

  const otherDatabases = $derived(
    databaseStore.databases.filter(
      (db) => db.id !== databaseStore.activeDatabaseId && db.status !== 'requires_extension'
    )
  );

  let retrying = $state(false);
  let copied = $state(false);
  let error = $state<string | null>(null);

  async function retry() {
    retrying = true;
    error = null;
    try {
      await databaseStore.retryUpgrade();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
      log.error('Failed to retry the database upgrade', err);
    } finally {
      retrying = false;
    }
  }

  async function copyReport() {
    error = null;
    try {
      await window.navigator.clipboard.writeText(failed.report);
      copied = true;
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
      log.error('Failed to copy the upgrade report', err);
    }
  }
</script>

<div class="flex h-full items-center justify-center p-8">
  <div class="max-w-[560px]" role="alert">
    <h2 class="text-foreground mb-2 text-lg font-semibold">
      {upgradeFailureHeadline(failed.failure)}
    </h2>
    <p class="text-muted-foreground mb-4 break-words text-sm leading-relaxed">
      {upgradeFailureDetail(failed.failure)}
    </p>
    {#if error}
      <p class="text-destructive mb-4 text-sm font-medium">Couldn't do that: {error}</p>
    {/if}
    <div class="flex gap-2">
      <Button size="sm" disabled={retrying} onclick={retry}>
        {retrying ? 'Trying again…' : 'Try again'}
      </Button>
      <Button variant="outline" size="sm" onclick={copyReport}>
        {copied ? 'Report copied' : 'Copy report'}
      </Button>
    </div>
    {#if otherDatabases.length > 0}
      <p class="text-muted-foreground mb-2 mt-6 text-sm">Or open another database:</p>
      <div class="flex flex-col gap-1.5">
        {#each otherDatabases as db (db.id)}
          <Button
            variant="ghost"
            size="sm"
            class="justify-start"
            onclick={() => databaseStore.switchTo(db.id)}
          >
            {db.name}
          </Button>
        {/each}
      </div>
    {/if}
  </div>
</div>
