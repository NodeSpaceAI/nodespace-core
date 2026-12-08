<!--
  CommentCountButton - a comment bubble and how many comments and replies a node has.

  With none it shows only the bubble, and the row or header that holds it decides when
  to show it (on hover), so a person can add the first comment. Clicking it opens the
  viewer's Comments panel on the node.
-->

<script lang="ts">
  let {
    count,
    onclick,
    active = false,
    size = 'row'
  }: {
    count: number;
    onclick: (_event: MouseEvent) => void;
    /** The panel is open on this node (or, in the header, open at all). */
    active?: boolean;
    /** `row` beside a node, `header` in the viewer's header. */
    size?: 'row' | 'header';
  } = $props();

  const label = $derived(
    count === 0 ? 'Add a comment' : `${count} ${count === 1 ? 'comment' : 'comments'}`
  );
</script>

<button
  type="button"
  class="comment-count comment-count--{size}"
  class:comment-count--empty={count === 0}
  class:comment-count--active={active}
  aria-label={label}
  title={label}
  data-comment-count
  {onclick}
>
  <svg viewBox="0 0 16 16" aria-hidden="true">
    <path d="M2.5 3.5h11v7h-6l-3 2.5v-2.5h-2z" />
  </svg>
  {#if count > 0}<span>{count}</span>{/if}
</button>

<style>
  .comment-count {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 0.25rem;
    height: 1.5rem;
    padding: 0 0.375rem;
    border: none;
    border-radius: calc(var(--radius) - 4px);
    background: none;
    color: hsl(var(--muted-foreground));
    font-size: 0.75rem;
    line-height: 1.4;
    cursor: pointer;
  }

  .comment-count--header {
    height: 2rem;
    padding: 0 0.5rem;
    font-size: 0.875rem;
    font-weight: 500;
  }

  /* Focus reuses hover (DESIGN.md): painted properties only. */
  .comment-count:hover,
  .comment-count:focus-visible {
    background: hsl(var(--border));
    color: hsl(var(--foreground));
    outline: none;
  }

  .comment-count--active {
    background: hsl(var(--active-nav-background));
    color: hsl(var(--foreground));
  }

  .comment-count svg {
    width: 0.875rem;
    height: 0.875rem;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.6;
  }

  .comment-count--header svg {
    width: 1rem;
    height: 1rem;
  }
</style>
