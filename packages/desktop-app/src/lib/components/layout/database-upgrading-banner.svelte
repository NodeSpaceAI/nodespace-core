<!--
  Database upgrading banner.

  Mounted while a database may be upgrading: the daemon is upgrading one
  before it serves anything, or the app's first read of the database it just
  selected is pending (any database but the default is upgraded on its first
  open). There is no dialog before an upgrade; once a running upgrade is on
  record and the wait has passed a couple of seconds, this shows a progress
  line, so the wait does not look like a hang. A quicker open shows nothing.
-->
<script lang="ts">
  import { onMount } from 'svelte';
  import { getDatabaseUpgrade, type DatabaseUpgrading } from '$lib/services/daemon-status';
  import { createLogger } from '$lib/utils/logger';

  /** How long the wait runs before the line appears. */
  const UPGRADE_LINE_DELAY_MS = 2000;
  /** How often to look for the record of a running upgrade. */
  const UPGRADE_LOOK_MS = 1000;

  const log = createLogger('DatabaseUpgradingBanner');

  let upgrade = $state<DatabaseUpgrading | null>(null);
  let waited = $state(false);

  function look() {
    getDatabaseUpgrade()
      .then((u) => {
        upgrade = u;
      })
      .catch((err) => log.warn('Failed to read the running upgrade', err));
  }

  onMount(() => {
    look();
    const poll = setInterval(look, UPGRADE_LOOK_MS);
    const delay = setTimeout(() => {
      waited = true;
    }, UPGRADE_LINE_DELAY_MS);
    return () => {
      clearInterval(poll);
      clearTimeout(delay);
    };
  });
</script>

{#if waited && upgrade}
  <div class="database-upgrading-banner" role="status">
    <span>
      Updating your database to the new version of NodeSpace. A backup was made first. This can
      take a few minutes.
    </span>
    <span class="path" title={`Level ${upgrade.fromLevel} to ${upgrade.toLevel}`}>
      {upgrade.databasePath}
    </span>
  </div>
{/if}

<style>
  .database-upgrading-banner {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 0.75rem;
    padding: 0.5rem 1rem;
    background: hsl(var(--muted) / 0.5);
    border-bottom: 1px solid hsl(var(--border));
    color: hsl(var(--muted-foreground));
    font-size: 0.875rem;
    z-index: 100;
  }

  .path {
    font-family: 'SF Mono', Monaco, 'Cascadia Code', 'Roboto Mono', Consolas, monospace;
    font-size: 0.75rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }
</style>
