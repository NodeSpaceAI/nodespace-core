<!--
  CommentsPanel - every comment under the root node a viewer is open on.

  The threads come in the order the daemon returns them: the root's own first, then
  each descendant's in outline order. On one node, the range comments whose highlight is
  drawn come first; a range comment whose highlight is lost follows among the whole-node
  comments, oldest first, with its quote struck through. A separator sets the root's
  comments off from its descendants' when there are both. Each node's threads sit in one
  group (`data-comment-group`), which the viewer's bracket lines join to the node. The
  composer at the bottom adds a comment on the node the panel is open on, on the text
  selected in it when the panel was opened from a selection. When the daemon cannot be
  reached the panel says so and shows no count, never none.
-->

<script lang="ts">
  import { Button } from '$lib/components/ui/button';
  import { commentsStore, countThreads } from '$lib/stores/comments.svelte';
  import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
  import { stripMarkdown } from '$lib/services/markdown-utils';
  import type { CommentRange, CommentThread as Thread } from '$lib/types';
  import { createLogger } from '$lib/utils/logger';
  import CommentThread from './comment-thread.svelte';

  const log = createLogger('CommentsPanel');

  /** How much of a node's text the composer's placeholder quotes. */
  const PLACEHOLDER_QUOTE_LENGTH = 28;

  let {
    rootId,
    paneId,
    targetId,
    activeCommentId,
    selection = null
  }: {
    rootId: string;
    paneId: string;
    /** The node the panel is open on. */
    targetId: string;
    activeCommentId: string | null;
    /** Text selected on the node: the new comment covers it. */
    selection?: CommentRange | null;
  } = $props();

  // Transient buffer for the comment being written.
  let draft = $state('');
  let busy = $state(false);
  let failure = $state<string | null>(null);

  const comments = $derived(commentsStore.get(rootId));

  /** A highlighted range comment, which comes before the node's other comments. */
  const drawn = (thread: Thread) => thread.range !== null && !thread.highlightLost;

  /**
   * Consecutive threads on one node: those with a drawn highlight in the order they came,
   * then the whole-node ones and those whose highlight is lost, oldest first.
   */
  const groups = $derived.by(() => {
    if (comments?.status !== 'ready') return [];
    const result: Array<{ targetId: string; threads: Thread[] }> = [];
    for (const thread of comments.threads) {
      const last = result.at(-1);
      if (last?.targetId === thread.targetId) last.threads.push(thread);
      else result.push({ targetId: thread.targetId, threads: [thread] });
    }
    for (const group of result) {
      const rest = group.threads
        .filter((t) => !drawn(t))
        .sort(
          (a, b) =>
            a.comment.createdAt.localeCompare(b.comment.createdAt) ||
            a.comment.id.localeCompare(b.comment.id)
        );
      group.threads = [...group.threads.filter(drawn), ...rest];
    }
    return result;
  });

  // A mention in a quote is one placeholder character; it shows as `@`.
  const selectionQuote = $derived(selection?.quote.replaceAll('\uFFFC', '@') ?? null);

  /** The root's comments come first; a separator follows them when others come after. */
  const separatorAfterRoot = $derived(groups.length > 1 && groups[0].targetId === rootId);

  const placeholder = $derived.by(() => {
    if (selection) return 'Comment on the selected text';
    if (targetId === rootId) return 'Add a comment';
    const text = stripMarkdown(sharedNodeStore.getNode(targetId)?.content ?? '').trim();
    if (!text) return 'Comment on this node';
    const quoted =
      text.length > PLACEHOLDER_QUOTE_LENGTH ? `${text.slice(0, PLACEHOLDER_QUOTE_LENGTH)}…` : text;
    return `Comment on “${quoted}”`;
  });

  async function addComment() {
    const text = draft.trim();
    if (!text || busy) return;
    busy = true;
    failure = null;
    try {
      const id = await commentsStore.addComment(rootId, targetId, text, selection);
      draft = '';
      // The new comment is marked as open, and the selection is spent.
      commentsStore.openPanel(paneId, rootId, targetId, id, false);
    } catch (error) {
      log.error('Could not add the comment', error);
      // A selection is refused for good once its text has changed: retrying cannot help.
      failure = selection
        ? 'Could not add the comment. If the text changed, select it again.'
        : 'Could not add the comment. Try once more.';
    } finally {
      busy = false;
    }
  }
</script>

<aside class="comments-panel" aria-label="Comments" data-comments-panel>
  <header class="comments-panel__head">
    <h2>Comments</h2>
    {#if comments?.status === 'ready'}
      <span class="comments-panel__count">{countThreads(comments.threads)}</span>
    {/if}
    <button
      type="button"
      class="comments-panel__close"
      aria-label="Close comments"
      title="Close comments"
      onclick={() => commentsStore.closePanel(paneId, rootId)}
    >
      <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M4 4l8 8M12 4l-8 8" /></svg>
    </button>
  </header>

  <div class="comments-panel__list" data-comments-list>
    {#if comments?.status === 'unavailable'}
      <p class="comments-panel__note">
        Comments are unavailable: NodeSpace could not reach its daemon. They show again when it
        is back.
      </p>
    {:else if comments?.status === 'ready' && groups.length === 0}
      <p class="comments-panel__note">No comments yet.</p>
    {:else}
      {#each groups as group, index (group.targetId)}
        {#if index === 1 && separatorAfterRoot}
          <hr class="comments-panel__separator" data-comments-separator />
        {/if}
        <div data-comment-group={group.targetId}>
          {#each group.threads as thread (thread.comment.id)}
            <CommentThread
              {thread}
              {rootId}
              active={thread.comment.id === activeCommentId}
              onselect={() =>
                commentsStore.openPanel(paneId, rootId, thread.targetId, thread.comment.id, false)}
            />
          {/each}
        </div>
      {/each}
    {/if}
  </div>

  {#if comments?.status !== 'unavailable'}
    <div class="comments-panel__composer" data-comments-composer>
      {#if selectionQuote !== null}
        <div class="comments-panel__quote" data-comments-selection>{selectionQuote}</div>
      {/if}
      <textarea
        aria-label="New comment"
        {placeholder}
        bind:value={draft}
        disabled={busy}
        onkeydown={(e) => {
          if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) void addComment();
        }}
      ></textarea>
      {#if failure}<p class="comments-panel__failure" role="alert">{failure}</p>{/if}
      <div class="comments-panel__row">
        {#if targetId !== rootId || selection}
          <Button size="sm" variant="secondary" onclick={() => commentsStore.openPanel(paneId, rootId, rootId)}>
            Cancel
          </Button>
        {/if}
        <Button size="sm" variant="default" disabled={busy || !draft.trim()} onclick={addComment}>
          Comment
        </Button>
      </div>
    </div>
  {/if}
</aside>

<style>
  .comments-panel {
    width: 20rem;
    flex: none;
    display: flex;
    flex-direction: column;
    min-height: 0;
    border-left: 1px solid hsl(var(--border));
    background: hsl(var(--background));
  }

  .comments-panel__head {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    height: 3rem;
    padding: 0 0.5rem 0 1rem;
    border-bottom: 1px solid hsl(var(--border));
  }

  .comments-panel__head h2 {
    margin: 0;
    font-size: 0.875rem;
    font-weight: 500;
    line-height: 1.4;
  }

  .comments-panel__count {
    font-size: 0.75rem;
    color: hsl(var(--muted-foreground));
  }

  .comments-panel__close {
    margin-left: auto;
    width: 2rem;
    height: 2rem;
    display: grid;
    place-items: center;
    border: none;
    background: none;
    border-radius: calc(var(--radius) - 2px);
    color: hsl(var(--muted-foreground));
    cursor: pointer;
  }

  .comments-panel__close:hover,
  .comments-panel__close:focus-visible {
    background: hsl(var(--border));
    color: hsl(var(--foreground));
    outline: none;
  }

  .comments-panel__close svg {
    width: 1rem;
    height: 1rem;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.6;
  }

  .comments-panel__list {
    flex: 1;
    overflow-y: auto;
  }

  /* Sets the root's own comments off from its descendants'. */
  .comments-panel__separator {
    margin: 0;
    height: 0.5rem;
    border: none;
    border-bottom: 1px solid hsl(var(--border));
    background: hsl(var(--muted));
  }

  .comments-panel__note {
    margin: 0;
    padding: 1.5rem 1rem;
    font-size: 0.875rem;
    color: hsl(var(--muted-foreground));
  }

  .comments-panel__composer {
    border-top: 1px solid hsl(var(--border));
    padding: 0.75rem 1rem;
    display: grid;
    gap: 0.5rem;
  }

  /* The selected text the new comment covers, as a thread shows its quote. */
  .comments-panel__quote {
    font-size: 0.875rem;
    line-height: 1.5;
    color: hsl(var(--muted-foreground));
    padding-left: 0.5rem;
    border-left: 2px solid hsl(var(--primary));
    white-space: pre-wrap;
  }

  .comments-panel__composer textarea {
    width: 100%;
    min-height: 4rem;
    resize: vertical;
    font: inherit;
    font-size: 0.875rem;
    line-height: 1.5;
    color: hsl(var(--foreground));
    background: hsl(var(--background));
    border: 1px solid hsl(var(--input));
    border-radius: calc(var(--radius) - 2px);
    padding: 0.5rem 0.625rem;
  }

  .comments-panel__composer textarea:focus-visible {
    outline: none;
    border-color: hsl(var(--ring));
  }

  .comments-panel__row {
    display: flex;
    justify-content: flex-end;
    gap: 0.5rem;
  }

  .comments-panel__failure {
    margin: 0;
    font-size: 0.75rem;
    color: hsl(var(--destructive));
  }
</style>
