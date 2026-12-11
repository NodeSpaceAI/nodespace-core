<!--
  Upgrade notice banner.

  After the daemon has upgraded a database, says once that it did and where
  the copy of the old one is kept. The notice is taken from the daemon, which
  removes it as it returns it, when this mounts and whenever the daemon turns
  healthy. The app shell keys it by the active database, so a database that
  becomes active, whose first open may be what upgrades it, is asked too.
-->
<script lang="ts">
  import { onMount } from 'svelte';
  import { onDaemonReconnect } from '$lib/services/daemon-status';
  import {
    takeUpgradeNotice,
    upgradeNoticeText,
    type DatabaseUpgradeNotice
  } from '$lib/services/database-upgrade';
  import { databaseStore } from '$lib/stores/database.svelte';
  import { createLogger } from '$lib/utils/logger';

  const log = createLogger('UpgradeNoticeBanner');

  let notice = $state<DatabaseUpgradeNotice | null>(null);

  function take(id: string | null) {
    takeUpgradeNotice(id)
      .then((n) => {
        if (n) notice = n;
      })
      .catch((err) => log.debug('No upgrade notice to read', err));
  }

  onMount(() => {
    take(databaseStore.activeDatabaseId);
    return onDaemonReconnect(() => take(databaseStore.activeDatabaseId));
  });
</script>

{#if notice}
  <div class="upgrade-notice-banner" role="status">
    <span>{upgradeNoticeText(notice)}</span>
    <button onclick={() => (notice = null)}>Dismiss</button>
  </div>
{/if}

<style>
  .upgrade-notice-banner {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 1rem;
    padding: 0.5rem 1rem;
    background: hsl(var(--muted) / 0.5);
    border-bottom: 1px solid hsl(var(--border));
    color: hsl(var(--foreground));
    font-size: 0.875rem;
    z-index: 100;
  }

  span {
    min-width: 0;
    overflow-wrap: anywhere;
  }

  button {
    flex-shrink: 0;
    padding: 0.2rem 0.75rem;
    border-radius: 4px;
    border: 1px solid hsl(var(--border));
    background: transparent;
    color: inherit;
    cursor: pointer;
    font-size: 0.8rem;
  }

  button:hover {
    background: hsl(var(--muted));
  }
</style>
