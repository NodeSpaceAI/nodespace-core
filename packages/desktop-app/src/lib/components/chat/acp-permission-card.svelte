<!--
  AcpPermissionCard - the agent is blocked on a permission request.

  Shows only the once-only choices (allow once, reject once) and a Cancel that
  answers `cancelled`. An "always" choice makes the agent write a standing rule
  into its own settings, so it is never offered here. The card is a live
  region (`role="alert"`) so it is announced when it appears, every choice is a
  native button named in words, and it answers at most once per request.

  The words on a choice are NodeSpace's own ("Allow once", "Reject once"), never
  the agent's: an agent-supplied name could say something the choice does not
  do. Focus moves to the card when it appears and, through `onAnswered`, away
  from it when it is answered, so it never drops to the page. A failed answer
  is shown and the choices are available again.

  Each choice carries an explicit `tabindex="0"`: WebKit (the macOS WKWebView)
  leaves plain buttons out of the Tab order unless full keyboard access is on,
  so without it the card could not be reached or answered from the keyboard.
-->

<script lang="ts">
  import { onMount } from 'svelte';
  import type { AcpPermissionOutcome, AcpPermissionRequest } from '$lib/types/acp-session';
  import {
    onceOnlyOptions,
    permissionOptionKindLabel,
    toolKindLabel
  } from '$lib/utils/acp-chat';

  let {
    request,
    onAnswer,
    onAnswered
  }: {
    request: AcpPermissionRequest;
    /** Absent when the session cannot take an answer: the choices are shown disabled. */
    onAnswer?: (_requestId: string, _outcome: AcpPermissionOutcome) => void | Promise<void>;
    /** Called as soon as an answer is sent, so the viewer can take focus off the card. */
    onAnswered?: () => void;
  } = $props();

  const options = $derived(onceOnlyOptions(request.options));

  /** The request already answered from this card; a new request starts fresh. */
  let answeredId = $state<string | null>(null);
  const answered = $derived(answeredId === request.requestId);

  let failure = $state<string | null>(null);
  let sectionEl: HTMLElement | undefined = $state();

  onMount(() => sectionEl?.focus());

  const uid = $props.id();
  const titleId = `${uid}-title`;
  const detailId = `${uid}-detail`;

  function answer(outcome: AcpPermissionOutcome): void {
    if (answered || !onAnswer) return;
    const requestId = request.requestId;
    answeredId = requestId;
    failure = null;
    onAnswered?.();
    new Promise<void>((resolve) => resolve(onAnswer(requestId, outcome))).catch((err: unknown) => {
      if (answeredId !== requestId) return;
      answeredId = null;
      failure = err instanceof Error ? err.message : String(err);
      sectionEl?.focus();
    });
  }
</script>

<section
  bind:this={sectionEl}
  tabindex="-1"
  class="acp-permission"
  role="alert"
  aria-labelledby={titleId}
  aria-describedby={detailId}
  data-request-id={request.requestId}
>
  <h3 id={titleId} class="acp-permission-title">Permission needed</h3>
  <p id={detailId} class="acp-permission-detail">
    <span class="acp-permission-kind">{toolKindLabel(request.toolKind)}</span>
    {request.toolTitle}
  </p>
  {#if options.length === 0}
    <p class="acp-permission-note">The agent offered no one-time choice. You can cancel the request.</p>
  {/if}
  <div class="acp-permission-actions" role="group" aria-label="Choose a response">
    {#each options as option (option.optionId)}
      <button
        type="button"
        tabindex="0"
        class="acp-permission-button"
        class:allow={option.kind === 'allow_once'}
        data-option-id={option.optionId}
        disabled={answered || !onAnswer}
        onclick={() => answer({ selected: option.optionId })}
      >
        <span class="acp-permission-choice">{permissionOptionKindLabel(option.kind)}</span>
      </button>
    {/each}
    <button
      type="button"
      tabindex="0"
      class="acp-permission-button"
      data-option-id="cancel"
      disabled={answered || !onAnswer}
      onclick={() => answer('cancelled')}
    >
      <span class="acp-permission-choice">Cancel request</span>
    </button>
  </div>
  {#if failure}
    <p class="acp-permission-note error" role="alert">
      Could not send the answer: {failure}. You can answer again.
    </p>
  {/if}
  {#if answered}
    <p class="acp-permission-note" role="status">Answer sent.</p>
  {/if}
</section>

<style>
  .acp-permission {
    margin: 0.5rem 1rem;
    padding: 0.75rem 1rem;
    border: 2px solid hsl(var(--primary));
    border-radius: 0.5rem;
    background: hsl(var(--card));
    color: hsl(var(--card-foreground));
    font-size: 0.875rem;
  }

  .acp-permission-title {
    margin: 0 0 0.25rem;
    font-size: 0.9375rem;
    font-weight: 600;
  }

  .acp-permission-detail {
    margin: 0 0 0.5rem;
    word-break: break-word;
  }

  .acp-permission-kind {
    display: inline-block;
    margin-right: 0.375rem;
    padding: 0 0.375rem;
    border: 1px solid hsl(var(--border));
    border-radius: 0.25rem;
    font-size: 0.75rem;
    color: hsl(var(--muted-foreground));
  }

  .acp-permission-note {
    margin: 0 0 0.5rem;
    font-size: 0.8125rem;
    color: hsl(var(--muted-foreground));
  }

  .acp-permission-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
  }

  .acp-permission-button {
    display: inline-flex;
    flex-direction: column;
    align-items: flex-start;
    padding: 0.375rem 0.75rem;
    border: 1px solid hsl(var(--border));
    border-radius: 0.375rem;
    background: hsl(var(--background));
    color: hsl(var(--foreground));
    font: inherit;
    cursor: pointer;
  }

  .acp-permission-button.allow {
    border-color: hsl(var(--primary));
  }

  .acp-permission-button:hover:not(:disabled) {
    background: hsl(var(--accent));
  }

  .acp-permission-button:disabled {
    opacity: 0.6;
    cursor: default;
  }

  .acp-permission-choice {
    font-weight: 600;
  }

  .acp-permission-note.error {
    color: hsl(var(--destructive));
  }
</style>
