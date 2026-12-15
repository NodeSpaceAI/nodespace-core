<script lang="ts">
  /**
   * Non-blocking update banner, in one of three states (`updateStatus.banner`):
   * - `available`: a newer version exists. "Download" opens the location the
   *   update source named and is shown only when it named one.
   * - `ready`: the app has downloaded an update it can install itself.
   *   "Restart to update" applies it and relaunches.
   * - `failed`: installing it failed. The installer's message, cut short and
   *   rendered as text, and "Download" as above.
   * Nothing shows while the app downloads an update. "Later" is always shown,
   * and dismissal is per version.
   */
  import { updateStatus } from '$lib/stores/update-status.svelte';

  let downloading = $state(false);

  async function onDownload() {
    downloading = true;
    try {
      await updateStatus.download();
    } finally {
      downloading = false;
    }
  }
</script>

{#if updateStatus.showBanner}
  <div class="update-banner" role="status" aria-live="polite">
    <span class="msg">
      {#if updateStatus.banner === 'ready'}
        NodeSpace <strong>{updateStatus.bannerVersion}</strong> is ready to install
      {:else if updateStatus.banner === 'failed'}
        NodeSpace <strong>{updateStatus.bannerVersion}</strong> could not be installed{updateStatus.failureText
          ? ':'
          : '.'}
        {#if updateStatus.failureText}<span class="reason">{updateStatus.failureText}</span>{/if}
        {#if updateStatus.canDownload}<span class="cur">Download it to install it yourself.</span>{/if}
      {:else}
        NodeSpace <strong>{updateStatus.bannerVersion}</strong> is available
        <span class="cur">(you have {updateStatus.current})</span>
      {/if}
    </span>
    <span class="actions">
      {#if updateStatus.banner === 'ready'}
        <button
          class="primary"
          onclick={() => updateStatus.restartToUpdate()}
          disabled={updateStatus.restarting}
        >
          {updateStatus.restarting ? 'Restarting…' : 'Restart to update'}
        </button>
      {:else if updateStatus.canDownload}
        <button class="primary" onclick={onDownload} disabled={downloading}>
          {downloading ? 'Opening…' : 'Download'}
        </button>
      {/if}
      <button class="dismiss" onclick={() => updateStatus.dismiss()} aria-label="Dismiss update notice">
        Later
      </button>
    </span>
  </div>
{/if}

<style>
  .update-banner {
    position: fixed;
    top: 8px;
    left: 50%;
    transform: translateX(-50%);
    z-index: 1000;
    display: flex;
    align-items: center;
    gap: 14px;
    max-width: calc(100vw - 32px);
    padding: 8px 12px;
    border-radius: var(--radius);
    background: hsl(var(--popover));
    color: hsl(var(--popover-foreground));
    border: 1px solid hsl(var(--border));
    font-size: 13px;
  }
  .msg {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .cur {
    color: hsl(var(--muted-foreground));
  }
  .actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
  }
  button {
    font: inherit;
    padding: 4px 12px;
    border-radius: 6px;
    cursor: pointer;
    border: 1px solid transparent;
  }
  .primary {
    background: hsl(var(--primary));
    color: hsl(var(--primary-foreground));
  }
  .primary:hover:not(:disabled) {
    background: hsl(var(--primary-hover));
  }
  .primary:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .dismiss {
    background: transparent;
    color: hsl(var(--muted-foreground));
    border-color: hsl(var(--border));
  }
  .dismiss:hover {
    color: hsl(var(--foreground));
  }
</style>
