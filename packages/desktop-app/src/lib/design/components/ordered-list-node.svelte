<!--
  OrderedListNode - Wraps BaseNode with ordered list-specific functionality

  Responsibilities:
  - Stores each line with the number it was written with ("2. second" stays as typed);
    a line with no number gets the next one
  - Shows the lines numbered by position (1, 2, 3...) whatever numbers are stored
  - Multiline editing with Shift+Enter to add the next numbered line
  - Sets each line as a hanging indent: wrapped lines start under the text, not the number
  - Forwards all other events to BaseNode
-->

<script lang="ts">
  import BaseNode from './base-node.svelte';
  import type {
    ContentChangedDetail,
    CreateNewNodeDetail,
    NodeCallbackProps
  } from '$lib/design/components/node-row-types';
  import { rowNodeFor } from '$lib/design/components/row-node.svelte';
  import {
    ORDERED_LIST_LINE_NUMBER,
    insertOrderedListLineBreak,
    numberOrderedListLines,
    orderedListDisplayLines
  } from '$lib/types/ordered-list-node';

  // The node is read from the store by id; edits go to the parent through onContentChanged
  let {
    nodeId,
    autoFocus = false,
    ...callbacks
  }: {
    nodeId: string;
    autoFocus?: boolean;
  } & NodeCallbackProps = $props();

  const row = rowNodeFor(() => nodeId);
  const content = $derived(row.content);
  const nodeType = $derived(row.nodeType);
  const children = $derived(row.children);

  // Ordered lists use multiline editing (Shift+Enter adds the next numbered line)
  // Merging into ordered-lists is refused by the plugin's acceptsContentMerge: false
  const editableConfig = { allowMultiline: true };

  // Ordered list metadata - enable markdown for inline formatting (bold, italic, code)
  // Note: List structure (1. 2. 3.) is preserved as plain text by marked-config.ts
  let listMetadata = $derived({
    disableMarkdown: false // Allow inline formatting like **bold**, *italic*, `code`
  });

  // Display content: lines numbered by position
  let displayContent = $derived(orderedListDisplayLines(content));

  // The hanging indent is the width of the widest number mark, in digits, measured
  // by the rulers below in the content's own font: the widest mark the view shows
  // (the line count) for the view, and the widest mark stored for the textarea,
  // which shows the stored marks. With tabular figures every digit has the same
  // width, so a run of zeros of that length measures as wide as any number of it.
  const lines = $derived(content.split('\n'));
  const viewMarkDigits = $derived(String(lines.length).length);
  const storedMarkDigits = $derived(
    Math.max(...lines.map((line) => ORDERED_LIST_LINE_NUMBER.exec(line)?.[1].length ?? 1))
  );
  let viewMarkWidth = $state(0);
  let storedMarkWidth = $state(0);

  /**
   * Handle content changes from BaseNode: each line keeps the number typed on it,
   * and a line with none gets the next one.
   */
  function handleContentChange(detail: ContentChangedDetail) {
    callbacks.onContentChanged?.({ content: numberOrderedListLines(detail.content) });
  }

  /**
   * Handle Shift+Enter: insert a newline followed by the next number with the caret
   * after it, then notify the controller through an input event. The browser default
   * is cancelled so the bare newline is not inserted too.
   */
  function handleKeyDown(event: KeyboardEvent) {
    if (event.key !== 'Enter' || !event.shiftKey) return;
    if (event.isComposing || event.defaultPrevented) return;
    const textarea = event.target as HTMLTextAreaElement;
    if (!(textarea instanceof HTMLTextAreaElement)) return;
    event.preventDefault();
    const result = insertOrderedListLineBreak(
      textarea.value,
      textarea.selectionStart,
      textarea.selectionEnd
    );
    textarea.value = result.value;
    textarea.setSelectionRange(result.caret, result.caret);
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
  }

  /**
   * Handle createNewNode - check if we should convert back to text
   */
  function handleCreateNewNode(detail: CreateNewNodeDetail) {
    // If the content no longer starts with a number mark, convert to text node
    if (detail.currentContent && !ORDERED_LIST_LINE_NUMBER.test(detail.currentContent.trim())) {
      // Remove the number mark from every line
      const cleanedContent = detail.currentContent
        .split('\n')
        .map((line: string) => line.replace(ORDERED_LIST_LINE_NUMBER, ''))
        .join('\n');

      detail.currentContent = cleanedContent;
      detail.nodeType = 'text'; // Convert to text node
    }

    callbacks.onCreateNewNode?.(detail);
  }
</script>

<!--
  Wrapper div for ordered-list-specific styling and keyboard event delegation.
  role="presentation": This div is purely for styling and event forwarding.
  All semantic meaning and interaction is handled by the BaseNode component below.
  Screen readers should skip this wrapper and focus on the content within BaseNode.
-->
<div
  class="ordered-list-node-wrapper"
  data-node-type="ordered-list"
  style:--ordered-list-view-mark-width="{viewMarkWidth}px"
  style:--ordered-list-stored-mark-width="{storedMarkWidth}px"
  onkeydown={handleKeyDown}
  role="presentation"
>
  <span class="ordered-list-mark-ruler" aria-hidden="true" bind:offsetWidth={viewMarkWidth}
    >{'0'.repeat(viewMarkDigits)}.{' '}</span
  >
  <span class="ordered-list-mark-ruler" aria-hidden="true" bind:offsetWidth={storedMarkWidth}
    >{'0'.repeat(storedMarkDigits)}.{' '}</span
  >
  <BaseNode
    {nodeId}
    {nodeType}
    {autoFocus}
    {content}
    {displayContent}
    {children}
    {editableConfig}
    metadata={listMetadata}
    {...callbacks}
    onCreateNewNode={handleCreateNewNode}
    onContentChanged={handleContentChange}
  />
</div>

<style>
  /* Ordered list wrapper */
  .ordered-list-node-wrapper {
    position: relative;
    /* width: 100% handled by parent .node-content-wrapper flex child rule */
  }

  /* Measures the widest number mark ("10. ") in the content's font; never shown */
  .ordered-list-mark-ruler {
    position: absolute;
    visibility: hidden;
    pointer-events: none;
    white-space: pre;
    font-size: 1rem;
    font-variant-numeric: tabular-nums;
  }

  /*
    Each line is a hanging indent, in the textarea and in the view: the first line of
    each item starts at the number, and every line it wraps onto starts at the text,
    one number mark's width in. "each-line" restarts that after every line break.
  */
  .ordered-list-node-wrapper :global(.node__content) {
    display: block;
    position: relative;
    white-space: pre-wrap;
    font-variant-numeric: tabular-nums; /* Use monospaced numbers for consistent alignment */
    text-indent: var(--ordered-list-view-mark-width) hanging each-line;
  }

  .ordered-list-node-wrapper :global(textarea.node__content) {
    text-indent: var(--ordered-list-stored-mark-width) hanging each-line;
  }

  /* An inline-block inside a line (a mention chip) sets its own text without the hang */
  .ordered-list-node-wrapper :global(.node__content *) {
    text-indent: 0;
  }
</style>
