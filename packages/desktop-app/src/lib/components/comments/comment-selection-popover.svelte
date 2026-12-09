<!--
  CommentSelectionPopover - the Comment action above text selected in a node's view.

  Shown at a viewport point above the selection. Choosing Comment opens the Comments
  panel on the node with the selection as the new comment's quote. It closes when the
  person presses elsewhere, presses Escape or scrolls. Pressing the button does not take
  focus, so the selection stays until the panel opens.
-->

<script lang="ts">
  import { onMount } from 'svelte';

  let {
    x,
    y,
    oncomment,
    onclose
  }: {
    /** The viewport point the popover is centred over, above the selection. */
    x: number;
    y: number;
    oncomment: () => void;
    onclose: () => void;
  } = $props();

  let element: HTMLDivElement | undefined = $state();

  // Listen on the document for what closes the popover while it is shown.
  onMount(() => {
    const away = (event: Event) => {
      if (!element?.contains(event.target as Node)) onclose();
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') onclose();
    };
    document.addEventListener('mousedown', away, true);
    document.addEventListener('keydown', escape, true);
    document.addEventListener('scroll', onclose, true);
    return () => {
      document.removeEventListener('mousedown', away, true);
      document.removeEventListener('keydown', escape, true);
      document.removeEventListener('scroll', onclose, true);
    };
  });
</script>

<div
  bind:this={element}
  class="comment-offer"
  style="left: {x}px; top: {y}px"
  role="toolbar"
  aria-label="Selected text"
  data-comment-offer
>
  <button type="button" onmousedown={(e) => e.preventDefault()} onclick={oncomment}>
    <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M2.5 3.5h11v7h-6l-3 2.5v-2.5h-2z" /></svg>
    Comment
  </button>
</div>

<style>
  /* Floats above the selection, styled as the slash-command dropdown: the one shadow
     the design allows. */
  .comment-offer {
    position: fixed;
    z-index: 1001;
    transform: translate(-50%, calc(-100% - 0.375rem));
    background: hsl(var(--popover));
    border: 1px solid hsl(var(--border));
    border-radius: var(--radius);
    box-shadow:
      0 4px 6px -1px rgb(0 0 0 / 0.1),
      0 2px 4px -2px rgb(0 0 0 / 0.1);
    padding: 0.25rem;
  }

  .comment-offer button {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    height: 2rem;
    padding: 0 0.625rem;
    border: none;
    background: none;
    border-radius: calc(var(--radius) - 2px);
    font: inherit;
    font-size: 0.875rem;
    font-weight: 500;
    color: hsl(var(--popover-foreground));
    cursor: pointer;
  }

  .comment-offer button:hover,
  .comment-offer button:focus-visible {
    background: hsl(var(--muted));
    outline: none;
  }

  .comment-offer svg {
    width: 1rem;
    height: 1rem;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.6;
  }
</style>
