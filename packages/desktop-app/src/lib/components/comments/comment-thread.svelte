<!--
  CommentThread - one comment with its replies in the Comments panel.

  A comment's text is markdown and is shown rendered, as a node's text is; an edit opens
  the raw text. A range comment shows the text it quoted above it, struck through with "text changed"
  when that text is no longer in the node. Each comment and reply shows its author when
  one is recorded, and its time. Edit and delete show on hover or focus, on each comment
  and reply the reader may change (one the thread marks locked offers neither, and an
  edit or delete question open on it closes when it is read again as locked); a delete
  asks first, saying how many replies go with a comment. Reply is offered to every reader.
  Replies are one level deep: only the comment takes replies.

  The text being written (an edit or a reply) is this component's own buffer; the thread
  itself is read from the comments store and never copied.
-->

<script lang="ts">
  import type { CommentThread } from '$lib/types';
  import type { NodeEnvelope } from '$lib/types';
  import { commentsStore } from '$lib/stores/comments.svelte';
  import { Button } from '$lib/components/ui/button';
  import ViewModeRenderer from '$lib/design/components/view-mode-renderer.svelte';
  import { createLogger } from '$lib/utils/logger';
  import { exactCommentTime, initialsOf, relativeCommentTime } from './comment-time';

  const log = createLogger('CommentThread');

  let {
    thread,
    rootId,
    active = false,
    onselect
  }: {
    thread: CommentThread;
    rootId: string;
    /** Marked as the open comment, as after following a link to it. */
    active?: boolean;
    /** The person pointed or moved focus into the thread: its node becomes the panel's target. */
    onselect: () => void;
  } = $props();

  // Transient buffers: what is being written, and which action is in progress.
  let editingId = $state<string | null>(null);
  let editDraft = $state('');
  let replying = $state(false);
  let replyDraft = $state('');
  let confirmingDeleteId = $state<string | null>(null);
  let busy = $state(false);
  let failure = $state<string | null>(null);

  // A mention in a quote is one placeholder character; it shows as `@`.
  const quote = $derived(thread.range?.quote.replaceAll('￼', '@') ?? null);

  function authorOf(id: string): string | null {
    return thread.authors[id]?.title ?? null;
  }

  async function run(action: () => Promise<void>, failed: string): Promise<boolean> {
    busy = true;
    failure = null;
    try {
      await action();
      return true;
    } catch (error) {
      log.error(failed, error);
      failure = `${failed}. The comments were read again; try once more.`;
      void commentsStore.refresh(rootId);
      return false;
    } finally {
      busy = false;
    }
  }

  function startEdit(item: NodeEnvelope) {
    editingId = item.id;
    editDraft = item.content;
    confirmingDeleteId = null;
  }

  async function saveEdit(item: NodeEnvelope) {
    const text = editDraft.trim();
    if (!text || text === item.content) {
      editingId = null;
      return;
    }
    if (await run(() => commentsStore.edit(rootId, item.id, item.version, text), 'Could not save the edit')) {
      editingId = null;
    }
  }

  async function confirmDelete(item: NodeEnvelope) {
    if (await run(() => commentsStore.remove(rootId, item.id, item.version), 'Could not delete')) {
      confirmingDeleteId = null;
    }
  }

  async function sendReply() {
    const text = replyDraft.trim();
    if (!text) return;
    if (await run(() => commentsStore.reply(rootId, thread.comment.id, text), 'Could not add the reply')) {
      replyDraft = '';
      replying = false;
    }
  }

  function deleteQuestion(isReply: boolean): string {
    if (isReply) return 'Delete this reply?';
    const n = thread.replies.length;
    if (n === 0) return 'Delete this comment?';
    return `Delete this comment and its ${n} ${n === 1 ? 'reply' : 'replies'}?`;
  }

  function focusOnMount(element: HTMLTextAreaElement) {
    element.focus();
  }
</script>

{#snippet entry(item: NodeEnvelope, isReply: boolean)}
  {@const author = authorOf(item.id)}
  <!-- A comment read again as locked closes its open edit or delete question. -->
  {@const locked = thread.locked.includes(item.id)}
  <div class="comment" class:comment--reply={isReply} data-comment-id={item.id}>
    <div class="comment__meta">
      {#if author}
        <span class="comment__avatar" aria-hidden="true">{initialsOf(author)}</span>
        <span class="comment__author">{author}</span>
      {/if}
      <time datetime={item.createdAt} title={exactCommentTime(item.createdAt)}>
        {relativeCommentTime(item.createdAt)}
      </time>
    </div>
    {#if editingId !== item.id || locked}
      {#if !locked}
        <div class="comment__actions">
          <button type="button" class="comment__icon" aria-label="Edit" title="Edit" onclick={() => startEdit(item)}>
            <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M10.5 2.5l3 3L6 13H3v-3z" /></svg>
          </button>
          <button
            type="button"
            class="comment__icon"
            aria-label="Delete"
            title="Delete"
            onclick={() => {
              confirmingDeleteId = item.id;
              editingId = null;
            }}
          >
            <svg viewBox="0 0 16 16" aria-hidden="true">
              <path d="M3 4.5h10M6.5 4.5V3h3v1.5M4.5 4.5l.5 9h6l.5-9" />
            </svg>
          </button>
        </div>
      {/if}
      <!-- The text is markdown, rendered as a node's text is (no raw HTML); an edit shows it raw. -->
      <div class="comment__body"><ViewModeRenderer content={item.content} enableBlockElements /></div>
    {:else}
      <div class="comment__form">
        <textarea
          aria-label="Edit comment"
          bind:value={editDraft}
          use:focusOnMount
          disabled={busy}
          onkeydown={(e) => {
            if (e.key === 'Escape') editingId = null;
            if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) void saveEdit(item);
          }}
        ></textarea>
        <div class="comment__row">
          <Button size="sm" variant="secondary" onclick={() => (editingId = null)}>Cancel</Button>
          <Button size="sm" variant="default" disabled={busy} onclick={() => saveEdit(item)}>Save</Button>
        </div>
      </div>
    {/if}
    {#if confirmingDeleteId === item.id && !locked}
      <div class="comment__confirm" role="alert">
        {deleteQuestion(isReply)}
        <div class="comment__row comment__row--start">
          <Button size="sm" variant="secondary" onclick={() => (confirmingDeleteId = null)}>Cancel</Button>
          <Button size="sm" variant="destructive" disabled={busy} onclick={() => confirmDelete(item)}>Delete</Button>
        </div>
      </div>
    {/if}
  </div>
{/snippet}

<!-- Pointing into a thread, or moving focus into it, makes its node the panel's target. -->
<article
  class="thread"
  class:thread--active={active}
  aria-label="Comment thread"
  data-comment-thread={thread.comment.id}
  onpointerdown={onselect}
  onfocusin={onselect}
>
  {#if quote !== null}
    <div class="thread__quote" class:thread__quote--lost={thread.highlightLost}>
      {#if thread.highlightLost}
        <s>{quote}</s><span class="thread__lost">text changed</span>
      {:else}
        {quote}
      {/if}
    </div>
  {/if}
  {@render entry(thread.comment, false)}
  {#each thread.replies as reply (reply.id)}
    {@render entry(reply, true)}
  {/each}
  {#if replying}
    <div class="comment__form">
      <textarea
        aria-label="Reply"
        placeholder="Reply"
        bind:value={replyDraft}
        use:focusOnMount
        disabled={busy}
        onkeydown={(e) => {
          if (e.key === 'Escape') replying = false;
          if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) void sendReply();
        }}
      ></textarea>
      <div class="comment__row">
        <Button size="sm" variant="secondary" onclick={() => (replying = false)}>Cancel</Button>
        <Button size="sm" variant="default" disabled={busy || !replyDraft.trim()} onclick={sendReply}>Reply</Button>
      </div>
    </div>
  {:else}
    <button type="button" class="thread__reply" onclick={() => (replying = true)}>Reply</button>
  {/if}
  {#if failure}<p class="thread__failure" role="alert">{failure}</p>{/if}
</article>

<style>
  .thread {
    padding: 0.75rem 1rem;
    border-bottom: 1px solid hsl(var(--border));
  }

  .thread--active {
    background: hsl(var(--muted));
  }

  .thread__quote {
    font-size: 0.875rem;
    line-height: 1.5;
    color: hsl(var(--muted-foreground));
    padding-left: 0.5rem;
    border-left: 2px solid hsl(var(--primary));
    margin-bottom: 0.375rem;
  }

  .thread__quote--lost {
    border-left-color: hsl(var(--warning));
  }

  .thread__lost {
    color: hsl(var(--warning));
    font-size: 0.75rem;
    margin-left: 0.375rem;
    white-space: nowrap;
  }

  .comment {
    position: relative;
  }

  .comment--reply {
    margin: 0.625rem 0 0 1rem;
  }

  .comment__meta {
    display: flex;
    align-items: center;
    gap: 0.375rem;
    min-height: 1.25rem;
    font-size: 0.75rem;
    line-height: 1.4;
    color: hsl(var(--muted-foreground));
  }

  .comment__avatar {
    width: 1.25rem;
    height: 1.25rem;
    border-radius: 9999px;
    background: hsl(var(--primary));
    color: hsl(var(--primary-foreground));
    font-size: 0.625rem;
    font-weight: 600;
    display: grid;
    place-items: center;
  }

  .comment__author {
    color: hsl(var(--foreground));
    font-weight: 500;
  }

  .comment__body {
    margin: 0.125rem 0 0;
    font-size: 0.875rem;
    line-height: 1.5;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .comment__actions {
    position: absolute;
    top: -0.25rem;
    right: -0.25rem;
    display: flex;
    visibility: hidden;
  }

  .comment:hover > .comment__actions,
  .comment:focus-within > .comment__actions {
    visibility: visible;
  }

  .comment__icon {
    width: 1.75rem;
    height: 1.75rem;
    display: grid;
    place-items: center;
    border: none;
    background: none;
    border-radius: calc(var(--radius) - 2px);
    color: hsl(var(--muted-foreground));
    cursor: pointer;
  }

  .comment__icon:hover,
  .comment__icon:focus-visible {
    background: hsl(var(--border));
    color: hsl(var(--foreground));
    outline: none;
  }

  .comment__icon svg {
    width: 1rem;
    height: 1rem;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.6;
  }

  .thread__reply {
    margin: 0.375rem 0 0 -0.25rem;
    padding: 0.125rem 0.25rem;
    border: none;
    background: none;
    border-radius: calc(var(--radius) - 4px);
    font-size: 0.75rem;
    font-weight: 500;
    color: hsl(var(--muted-foreground));
    cursor: pointer;
  }

  .thread__reply:hover,
  .thread__reply:focus-visible {
    background: hsl(var(--border));
    color: hsl(var(--foreground));
    outline: none;
  }

  .comment__form {
    display: grid;
    gap: 0.5rem;
    margin-top: 0.5rem;
  }

  .comment__form textarea {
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

  .comment__form textarea:focus-visible {
    outline: none;
    border-color: hsl(var(--ring));
  }

  .comment__row {
    display: flex;
    justify-content: flex-end;
    gap: 0.5rem;
  }

  .comment__row--start {
    justify-content: flex-start;
    margin-top: 0.375rem;
  }

  .comment__confirm {
    margin-top: 0.5rem;
    font-size: 0.875rem;
    line-height: 1.5;
  }


  .thread__failure {
    margin: 0.5rem 0 0;
    font-size: 0.75rem;
    color: hsl(var(--destructive));
  }
</style>
