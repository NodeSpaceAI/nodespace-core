<!--
  NodeRow - renders a single node row for BaseNodeViewer.

  Renders the chevron (for parent nodes) plus either the node's lazy-loaded plugin
  component or a plain BaseNode fallback (used while the plugin component loads, and
  for entity types that have no dedicated node component registered).

  The row is given an id and reads its node from the store by id. It holds no copy of the
  node, so editing another node does not re-evaluate this row.

  The node components report through typed callback props (NodeCallbackProps in
  node-row-types.ts). NodeRow binds them to the viewer's handlers, so the handlers are
  defined once in the viewer instead of duplicated across the plugin and fallback
  branches.
-->

<script lang="ts">
  import BaseNode from '$lib/design/components/base-node.svelte';
  import { pluginRegistry } from '$lib/plugins/plugin-registry';
  import { rendersAsEntityRow } from '$lib/design/components/node-type-predicates';
  import { HAS_RESOLVED_CHARACTER_RE } from '$lib/utils/node-display-title';
  import {
    extractFallbackDisplayContent,
    extractFallbackMetadata
  } from '$lib/design/components/fallback-node-render';
  import { RowNode, provideRowNode } from '$lib/design/components/row-node.svelte';
  import type { NodeComponentLoader } from '$lib/design/components/node-component-loader.svelte';
  import type { NodeRowCallbacks } from '$lib/design/components/node-row-types';
  import { getNodeServices } from '$lib/contexts/node-service-context.svelte';
  import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
  import CommentCountButton from '$lib/components/comments/comment-count-button.svelte';
  import { getCommentsView } from '$lib/contexts/comments-view-context';
  import { commentsStore } from '$lib/stores/comments.svelte';

  let {
    id,
    components,
    paneId,
    onCreateNewNode,
    onIndentNode,
    onOutdentNode,
    onNavigateArrow,
    onContentChanged,
    onNodeTypeChanged,
    onSlashCommandSelected,
    onTaskStateChanged,
    onCombineWithPrevious,
    onDeleteNode,
    onToggleExpanded
  }: {
    /** The row's node id; everything else about the node is read from the store by it. */
    id: string;
    components: NodeComponentLoader;
    paneId: string;
  } & NodeRowCallbacks = $props();

  const nodeManager = getNodeServices()?.nodeManager;

  // The node, read from the store by id (a blank text node for an unsaved placeholder row,
  // see row-node-read.ts).
  const row = new RowNode(() => id);
  // The node component below reads through this same RowNode (rowNodeFor), not a second one.
  provideRowNode(row);
  const node = $derived(row.node);

  // The viewer's blank row for an empty page has no stored node until the first keystroke.
  const isPlaceholder = $derived(!sharedNodeStore.hasNode(id));
  const hasChildren = $derived(row.children.length > 0);
  // Expanded by default; a placeholder row has no children to show
  const expanded = $derived(isPlaceholder ? false : (nodeManager?.getUIState(id)?.expanded ?? true));
  const loadedNodeComponent = $derived(components.get(row.nodeType));

  // The viewer this row is in, for its comment count; none outside a viewer, and none
  // until the comments are read (unavailable comments are not shown as none).
  const commentsView = getCommentsView();
  const commentCount = $derived(
    commentsView &&
      !isPlaceholder &&
      commentsStore.get(commentsView.rootId)?.status === 'ready'
      ? commentsStore.countOn(commentsView.rootId, id)
      : null
  );
  const commentsOpenHere = $derived(
    commentsView ? commentsStore.panel(commentsView.paneId, commentsView.rootId)?.targetId === id : false
  );

  function openComments(event: MouseEvent) {
    event.stopPropagation();
    if (!commentsView) return;
    commentsStore.openPanel(commentsView.paneId, commentsView.rootId, id);
  }

  /** Open a custom schema entity node in the other pane (or a new tab with modifier). */
  async function openEntity(event: MouseEvent) {
    event.preventDefault();
    event.stopPropagation();
    const { getNavigationService } = await import('$lib/services/navigation-service');
    if (event.metaKey || event.ctrlKey) {
      getNavigationService().navigateToNode(id, true, paneId);
    } else {
      getNavigationService().navigateToNodeInOtherPane(id, paneId);
    }
  }
</script>

<div class="node-content-wrapper">
  <!-- Chevron for parent nodes using design system approach -->
  {#if hasChildren}
    <button
      class="chevron-icon"
      tabindex="-1"
      class:expanded
      onclick={() => onToggleExpanded(id)}
      onkeydown={(e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          onToggleExpanded(id);
        }
      }}
      aria-label={expanded ? 'Collapse node' : 'Expand node'}
      aria-expanded={expanded}
    >
      <svg viewBox="0 0 16 16" xmlns="http://www.w3.org/2000/svg">
        <path d="M6 3l5 5-5 5-1-1 4-4-4-4 1-1z" />
      </svg>
    </button>
  {/if}

  <!-- Node viewer with stable component references - all nodes use plugin registry -->
  {#if loadedNodeComponent}
    <!-- Keyed on the id, not the type: the component takes this row's RowNode once, at mount
         (rowNodeFor), and every core type is the same component, so a type change keeps
         the textarea mounted. -->
    {#key id}
      {@const NodeComponent = loadedNodeComponent as typeof BaseNode}
      <NodeComponent
        nodeId={id}
        autoFocus={isPlaceholder}
        {onCreateNewNode}
        {onIndentNode}
        {onOutdentNode}
        {onNavigateArrow}
        onContentChanged={(detail) => onContentChanged(id, detail)}
        onNodeTypeChanged={(detail) => onNodeTypeChanged(id, detail)}
        onSlashCommandSelected={(detail) => onSlashCommandSelected(id, detail)}
        onTaskStateChanged={(detail) => onTaskStateChanged(id, detail)}
        {onCombineWithPrevious}
        {onDeleteNode}
      />
    {/key}
  {:else}
    <!-- Final fallback to BaseNode with key for re-rendering -->
    <!-- Fallback applies syntax stripping for known types (code-block, header, quote-block) -->
    <!-- Custom schema entities also render here (no lazy-loaded node component) -->
    {@const nodeHasTitleTemplate = pluginRegistry.hasTitleTemplate(node.nodeType)}
    {@const nodeTitleDisplay = nodeHasTitleTemplate
      ? node.title && HAS_RESOLVED_CHARACTER_RE.test(node.title)
        ? node.title
        : (pluginRegistry.getTitleTemplate(node.nodeType) ?? '')
      : undefined}
    {#key id}
      <BaseNode
        nodeId={id}
        nodeType={node.nodeType}
        autoFocus={isPlaceholder}
        content={node.content}
        readonly={nodeHasTitleTemplate}
        displayContentIsPlaceholder={nodeHasTitleTemplate && !(node.title && HAS_RESOLVED_CHARACTER_RE.test(node.title))}
        displayContent={nodeTitleDisplay !== undefined
          ? nodeTitleDisplay
          : extractFallbackDisplayContent(node.content, node.nodeType)}
        children={row.children}
        metadata={extractFallbackMetadata(node.nodeType, node.properties)}
        editableConfig={{ allowMultiline: true }}
        {onCreateNewNode}
        {onIndentNode}
        {onOutdentNode}
        {onNavigateArrow}
        onContentChanged={(detail) => onContentChanged(id, detail)}
        onNodeTypeChanged={(detail) => onNodeTypeChanged(id, detail)}
        onSlashCommandSelected={(detail) => onSlashCommandSelected(id, detail)}
        {onCombineWithPrevious}
        {onDeleteNode}
      />
    {/key}
    {#if rendersAsEntityRow(node.nodeType)}
      <button
        class="custom-entity-open-button"
        onclick={openEntity}
        type="button"
        aria-label="Open entity in dedicated viewer pane (Cmd+Click for new tab in same pane)"
        title="Open in viewer"
      >
        open
      </button>
    {/if}
  {/if}
  {#if commentCount !== null}
    <CommentCountButton count={commentCount} active={commentsOpenHere} onclick={openComments} />
  {/if}
</div>

<style>
  .node-content-wrapper {
    /* Wrapper for chevron + content */
    display: flex;
    align-items: flex-start;
    gap: 0.25rem; /* 4px gap between chevron/spacer and text content */
    position: relative; /* Enable absolute positioning for chevrons */
    width: 100%; /* Ensure wrapper fills parent so flex children can inherit */

    /* CSS-first positioning to match base-node.svelte implementation */
    /* Default values for normal text - adjusted for better circle alignment */
    --line-height: 1.875;
    --font-size: 1rem;
  }

  /* Open button for custom entity nodes (appears on hover like task open button) */
  .custom-entity-open-button {
    position: absolute;
    top: 0.25rem;
    right: 0.25rem;
    background: hsl(var(--background));
    border: 1px solid hsl(var(--border));
    color: hsl(var(--foreground));
    padding: 0.25rem 0.5rem;
    border-radius: 0.25rem;
    font-size: 0.75rem;
    cursor: pointer;
    opacity: 0;
    text-transform: lowercase;
    z-index: 5;
  }

  .node-content-wrapper:hover .custom-entity-open-button {
    opacity: 1;
  }

  .custom-entity-open-button:hover {
    background: hsl(var(--muted));
  }

  /* No focus treatment on the editor surface (Tab indents here); see .chevron-icon. */
  .custom-entity-open-button:focus-visible {
    outline: none;
  }

  /* Flex children (node wrappers) should fill available space */
  /* Use :global() to apply across component boundaries (TaskNode, CodeBlock, etc. have different scopes) */
  .node-content-wrapper > :global(:not(.chevron-icon):not(.chevron-spacer):not(.comment-count)) {
    flex: 1;
    min-width: 0; /* Allow flex item to shrink below content size if needed */
  }

  /* The comment count sits on the row's first line. With no comments it shows only while
     the row is hovered, to add the first one. */
  .node-content-wrapper > :global(.comment-count) {
    margin-top: 0.25rem;
  }

  .node-content-wrapper > :global(.comment-count--empty) {
    visibility: hidden;
  }

  .node-content-wrapper:hover > :global(.comment-count--empty),
  .node-content-wrapper > :global(.comment-count--empty:focus-visible),
  .node-content-wrapper > :global(.comment-count--active) {
    visibility: visible;
  }

  /*
    Chevron positioning system - matches circle positioning exactly

    POSITIONING FORMULA:
    The chevron must be vertically centered with the circles, which use:
    top: calc(0.25rem + (var(--font-size) * var(--line-height) / 2))

    Where:
    - 0.25rem = container top padding (.node has padding: 0.25rem)
    - line-height-px = font-size × line-height multiplier
    - This formula positions at the visual center of the first line of text

    HORIZONTAL POSITION:
    - Exactly halfway between parent and child circles
    - Parent is at current depth, child is at depth + 2.5rem (--node-spacing-indent)
    - Chevron positioned at -1.25rem (half of 2.5rem) from current node

    INHERITANCE:
    The --line-height-px variable is inherited from .node-content-wrapper
    which detects the header level of nested content using :has() selector
  */
  .chevron-icon {
    opacity: 0; /* Hidden by default - shows on hover */
    background: none;
    border: none;
    padding: 0.125rem; /* 2px padding for clickable area */
    cursor: pointer;
    border-radius: 0.125rem; /* 2px border radius */
    pointer-events: auto; /* Ensure chevron always receives pointer events */
    flex-shrink: 0;
    width: 1.25rem; /* Fixed 20px to match circle size */
    height: 1.25rem; /* Fixed 20px to match circle size */
    display: flex;
    align-items: center;
    justify-content: center;
    /* Position chevron exactly halfway between parent and child circles */
    position: absolute;
    left: calc(
      -1 * var(--node-spacing-indent) / 2 + var(--circle-offset)
    ); /* Halfway back to parent + parent circle offset */
    /* Use shared CSS variable from .node - single source of truth for vertical positioning */
    top: var(--icon-vertical-position);
    transform: translate(-50%, -50%); /* Center icon on coordinates, same as circles */
    z-index: 999; /* Very high z-index to ensure clickability over all other elements */
  }

  /*
    No focus treatment on the editor surface: Tab is bound to indent/outdent
    here, not focus traversal, so a ring would mark a key that is not
    navigating. The chevron is also out of the tab order (tabindex -1); this
    covers the keyboard-modality focus it can still take after a click or a
    programmatic focus. See DESIGN.md's focus rule.
  */
  .chevron-icon:focus-visible {
    outline: none;
  }

  .chevron-icon svg {
    width: 16px;
    height: 16px;
    fill: hsl(var(--node-text) / 0.5);
  }

  .chevron-icon:hover svg {
    fill: hsl(var(--node-text) / 0.5);
  }

  /* Show chevron only when hovering directly over this node's content wrapper (not child nodes) */
  .node-content-wrapper:hover > .chevron-icon {
    opacity: 1;
  }

  /* Expanded state: rotate 90 degrees to point down */
  .chevron-icon.expanded {
    transform: translate(-50%, -50%) rotate(90deg);
  }

  /* Mirror HeaderNode's heading scale (app.css tokens) so the chevron aligns with the heading */
  .node-content-wrapper:has(:global(.header-h1)) {
    --font-size: var(--heading-1-size);
    --line-height: var(--heading-1-lh);
    --icon-vertical-position: calc(0.25rem + (var(--font-size) * var(--line-height) / 2));
  }

  .node-content-wrapper:has(:global(.header-h2)) {
    --font-size: var(--heading-2-size);
    --line-height: var(--heading-2-lh);
    --icon-vertical-position: calc(0.25rem + (var(--font-size) * var(--line-height) / 2));
  }

  .node-content-wrapper:has(:global(.header-h3)) {
    --font-size: var(--heading-3-size);
    --line-height: var(--heading-3-lh);
    --icon-vertical-position: calc(0.25rem + (var(--font-size) * var(--line-height) / 2));
  }

  .node-content-wrapper:has(:global(.header-h4)),
  .node-content-wrapper:has(:global(.header-h5)),
  .node-content-wrapper:has(:global(.header-h6)) {
    --font-size: var(--heading-4-size);
    --line-height: var(--heading-4-lh);
    --icon-vertical-position: calc(0.25rem + (var(--font-size) * var(--line-height) / 2));
  }
</style>
