<!--
  ViewModeRenderer Component

  Renders markdown content for view mode WITHOUT using {@html}.
  Parses markdown into structured nodes and renders using Svelte components.

  This component produces identical visual output to raw marked/HTML rendering but
  avoids the ESLint svelte/no-at-html-tags warning by using structured rendering.

  Supports:
  - Bold (**text** or __text__) → <span class="markdown-bold">
  - Italic (*text* or _text_) → <span class="markdown-italic">
  - Strikethrough (~~text~~) → <del>
  - Inline code (`code`) → <code class="markdown-code-inline">
  - Line breaks (\n) → <br>
  - Blank lines (\n\n) → multiple <br>
  - Leading/trailing newlines preserved
  - disableMarkdown mode (raw text with line breaks only)
  - Without block elements, header and list syntax stay text (# Header, 1. Item)

  Range comment highlights (highlights + displayedText):
  - Each highlight is drawn as <mark class="comment-highlight"> over the text it covers,
    inside bold, links and mentions, which keep their own look
  - Drawn only when the rendered text is the daemon's displayed text (markHighlights)

  Block-level rendering (enableBlockElements: true):
  - Used by quote blocks and by a comment's text in the comment thread, which render
    full markdown
  - ## Heading → <h2 class="quote-heading">
  - - item → <ul><li> bullet list
-->

<script lang="ts">
  import {
    markHighlights,
    parseContent,
    splitNumberedLines,
    type ViewHighlight,
    type ViewNode
  } from './view-mode-parser';
  import NodeRefInline from './node-ref-inline.svelte';
  import { isSafeLinkHref } from '$lib/utils/safe-link';

  // Props using Svelte 5 $props() rune
  interface Props {
    content: string;
    displayContent?: string | null;
    disableMarkdown?: boolean;
    enableBlockElements?: boolean; // Enable h2, bullet lists for quote-blocks
    /**
     * Set each line as a numbered list item: its leading `N. ` in a column of its own,
     * its text, wrapped lines included, in the column beside it (ordered lists).
     */
    numberedLines?: boolean;
    /** The daemon's displayed text of the node, which the highlights' positions count. */
    displayedText?: string | null;
    /** Where the node's range comments are highlighted in its displayed text. */
    highlights?: readonly ViewHighlight[];
    /** The comment whose highlight is marked as open. */
    activeCommentId?: string | null;
  }

  let {
    content,
    displayContent = null,
    disableMarkdown = false,
    enableBlockElements = false,
    numberedLines = false,
    displayedText = null,
    highlights = [],
    activeCommentId = null
  }: Props = $props();

  // Compute nodes from content using $derived
  let viewNodes = $derived.by(() => {
    const sourceContent = displayContent ?? content;
    const nodes = parseContent(sourceContent, !disableMarkdown, enableBlockElements);
    return displayedText === null || disableMarkdown || enableBlockElements
      ? nodes
      : markHighlights(nodes, displayedText, highlights);
  });
</script>

<!-- Recursive node renderer -->
{#snippet renderNode(node: ViewNode)}
  {#if node.type === 'text'}
    {node.content}
  {:else if node.type === 'br'}
    <br>
  {:else if node.type === 'bold'}
    <span class="markdown-bold">{#each node.children as child}{@render renderNode(child)}{/each}</span>
  {:else if node.type === 'italic'}
    <span class="markdown-italic">{#each node.children as child}{@render renderNode(child)}{/each}</span>
  {:else if node.type === 'strikethrough'}
    <del>{#each node.children as child}{@render renderNode(child)}{/each}</del>
  {:else if node.type === 'bold-italic'}
    <span class="markdown-bold markdown-italic">{#each node.children as child}{@render renderNode(child)}{/each}</span>
  {:else if node.type === 'code'}
    <code class="markdown-code-inline">{node.content}</code>
  {:else if node.type === 'link' && isSafeLinkHref(node.href)}
    <a href={node.href} class="ns-noderef">{#each node.children as child}{@render renderNode(child)}{/each}</a>
  {:else if node.type === 'link'}
    {#each node.children as child}{@render renderNode(child)}{/each}
  {:else if node.type === 'noderef'}
    <NodeRefInline id={node.id} />
  {:else if node.type === 'heading'}
    {#if node.level === 1}
      <h1 class="quote-heading">{#each node.children as child}{@render renderNode(child)}{/each}</h1>
    {:else if node.level === 2}
      <h2 class="quote-heading">{#each node.children as child}{@render renderNode(child)}{/each}</h2>
    {:else if node.level === 3}
      <h3 class="quote-heading">{#each node.children as child}{@render renderNode(child)}{/each}</h3>
    {:else if node.level === 4}
      <h4 class="quote-heading">{#each node.children as child}{@render renderNode(child)}{/each}</h4>
    {:else if node.level === 5}
      <h5 class="quote-heading">{#each node.children as child}{@render renderNode(child)}{/each}</h5>
    {:else}
      <h6 class="quote-heading">{#each node.children as child}{@render renderNode(child)}{/each}</h6>
    {/if}
  {:else if node.type === 'list'}
    {#if node.ordered}
      <ol class="quote-list">{#each node.items as item}<li>{#each item as child}{@render renderNode(child)}{/each}</li>{/each}</ol>
    {:else}
      <ul class="quote-list">{#each node.items as item}<li>{#each item as child}{@render renderNode(child)}{/each}</li>{/each}</ul>
    {/if}
  {:else if node.type === 'paragraph'}
    <p class="quote-paragraph">{#each node.children as child}{@render renderNode(child)}{/each}</p>
  {:else if node.type === 'mark'}
    <mark
      class="comment-highlight"
      class:comment-highlight--active={node.commentId === activeCommentId}
      data-comment-id={node.commentId}
    >{#each node.children as child}{@render renderNode(child)}{/each}</mark>
  {/if}
{/snippet}

<!--
  Render all nodes. Numbered lines keep the rendered text the same as the flat form
  (each mark's text, each line's text and one <br> between lines), so offsets read from
  the DOM do not change; the markup stays on one line so no whitespace text is added.
-->
{#if numberedLines}
  {@const lines = splitNumberedLines(viewNodes)}
  {@const markDigits = Math.max(1, ...lines.map((line) => line.mark.length - 2))}
  <span class="numbered-lines" style:--numbered-mark-width="{markDigits + 1.5}ch">{#each lines as line, index}<span class="numbered-line__mark">{line.mark}</span>{#each line.children as child}{@render renderNode(child)}{/each}{#if index < lines.length - 1}<br>{/if}{/each}</span>
{:else}
  {#each viewNodes as node}
    {@render renderNode(node)}
  {/each}
{/if}

<style>
  /* A range comment's highlight: the muted fill behind the text, no underline, since
     links and mentions are already underlined. Clicking it opens its comment. One
     highlight is drawn as a mark per piece of text (inside bold, a link), so the marks
     take no rounded corners: they meet as one fill. */
  .comment-highlight {
    background: hsl(var(--muted));
    color: inherit;
    cursor: pointer;
  }

  /* The highlight of the comment open in the panel, as after following its link. */
  .comment-highlight--active {
    background: hsl(var(--primary) / 0.2);
  }

  /* Block-level element styles for quote blocks */

  /* Headings within quote blocks */
  .quote-heading {
    margin: 0.5em 0 0.25em 0;
    font-weight: 600;
    line-height: 1.3;
  }

  h1.quote-heading {
    font-size: 1.5em;
  }

  h2.quote-heading {
    font-size: 1.25em;
  }

  h3.quote-heading {
    font-size: 1.1em;
  }

  h4.quote-heading,
  h5.quote-heading,
  h6.quote-heading {
    font-size: 1em;
  }

  /* First heading in a quote block shouldn't have top margin */
  .quote-heading:first-child {
    margin-top: 0;
  }

  /* Lists within quote blocks */
  .quote-list {
    margin: 0.25em 0;
    padding-left: 1.5em;
  }

  .quote-list li {
    margin: 0.125em 0;
    line-height: 1.5;
  }

  /* Unordered list styling */
  ul.quote-list {
    list-style-type: disc;
  }

  /* Nested unordered lists use different markers */
  ul.quote-list ul.quote-list {
    list-style-type: circle;
  }

  /* Ordered list styling */
  ol.quote-list {
    list-style-type: decimal;
  }

  /* Paragraphs within quote blocks */
  .quote-paragraph {
    margin: 0.25em 0;
    line-height: 1.5;
  }

  /* First paragraph shouldn't have top margin */
  .quote-paragraph:first-child {
    margin-top: 0;
  }

  /* Last paragraph shouldn't have bottom margin */
  .quote-paragraph:last-child {
    margin-bottom: 0;
  }

  /*
    Numbered lines: each number is set right-aligned in a box exactly
    --numbered-mark-width wide (wider than the widest number), and every line wrapped
    after a line's first hangs by that same width, so a line's text and each of its
    wrapped lines start at one column and nothing is set under a number. The lines stay
    one run of text with a <br> between them, so they copy as "1. first\n2. second".
  */
  .numbered-lines {
    display: block;
    text-indent: var(--numbered-mark-width) hanging each-line;
  }

  .numbered-line__mark {
    display: inline-block;
    width: var(--numbered-mark-width);
    text-align: right;
    text-indent: 0;
    white-space: pre; /* the mark's trailing space is kept */
    font-variant-numeric: tabular-nums;
  }

  /* An inline-block inside a line (a mention chip) sets its own text without the hang */
  .numbered-lines :global(*) {
    text-indent: 0;
  }
</style>
