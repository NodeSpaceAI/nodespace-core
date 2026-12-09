<!--
  TaskNode - Wraps BaseNode with task-specific functionality

  Responsibilities:
  - Manages task state (pending/inProgress/completed)
  - Provides task-specific icon management
  - Handles task state changes via icon clicks
  - Forwards all other events to BaseNode

  Integration:
  - Uses icon registry for proper TaskIcon rendering
  - Maintains compatibility with BaseNode API
  - Works seamlessly in node tree structure
-->

<script lang="ts">
  import { getContext } from 'svelte';
  import BaseNode from './base-node.svelte';
  import type { NodeState } from '$lib/design/icons/registry';
  import { deriveTaskState, stripTaskMarker } from './task-state-syntax';
  import { getNavigationService } from '$lib/services/navigation-service';
  import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';
  import { rowNodeFor } from '$lib/design/components/row-node.svelte';

  // Get paneId from context (set by PaneContent) - identifies which pane this node is in
  const sourcePaneId = getContext<string>('paneId') ?? DEFAULT_PANE_ID;

  // The node is read from the store by id
  let {
    nodeId,
    autoFocus = false,
    onTaskStateChanged,
    ...callbacks
  }: {
    nodeId: string;
    autoFocus?: boolean;
  } & NodeCallbackProps = $props();

  const row = rowNodeFor(() => nodeId);
  const content = $derived(row.content);
  const nodeType = $derived(row.nodeType);
  const children = $derived(row.children);
  const metadata = $derived(row.metadata);

  // Track if user is actively typing (hide button during typing)
  let isTyping = $state(false);
  let typingTimer: ReturnType<typeof setTimeout> | undefined;

  function handleTypingStart() {
    isTyping = true;
    // Clear existing timer
    if (typingTimer) clearTimeout(typingTimer);
    // Hide button for 1 second after last keypress
    typingTimer = setTimeout(() => {
      isTyping = false;
    }, 1000);
  }

  // Reset typing state on mouse movement
  function handleMouseMove() {
    if (isTyping) {
      if (typingTimer) clearTimeout(typingTimer);
      isTyping = false;
    }
  }

  // Task-specific state management: metadata.taskState (pre-computed by extractNodeMetadata),
  // then content task syntax, then 'pending'
  let taskState = $derived(deriveTaskState(metadata, content));

  // TaskNodes use default single-line editing
  const editableConfig = {};

  // Create reactive metadata object
  let taskMetadata = $derived({ taskState });

  /**
   * Update task state and sync with node manager
   *
   * WHY THIS FUNCTION STILL EXISTS:
   * Even though taskState is now a derived value (computed automatically from content/metadata),
   * we still need this function to:
   * 1. Handle icon click events (user cycling through states)
   * 2. Report to the parent through callbacks (onContentChanged, onTaskStateChanged)
   * 3. Clean content when converting from other node types
   *
   * The function doesn't SET taskState directly anymore - instead it updates the underlying
   * content/metadata, and taskState automatically recomputes via $derived
   */
  function updateTaskState(newState: NodeState) {
    // Note: taskState is now $derived, so it will update automatically
    // when we update the content or metadata below

    // Clean the content if it has any shortcut syntax from node conversion
    const cleanedContent = stripTaskMarker(content);
    if (cleanedContent !== content) {
      // Only report a content change if content actually changed (prevents
      // a redundant updateNode that races updateTaskNode → VERSION_CONFLICT)
      callbacks.onContentChanged?.({ content: cleanedContent });
    }

    // Report the new task state
    onTaskStateChanged?.({
      nodeId,
      state: newState
    });
  }

  /**
   * Handle icon click to cycle through task states
   */
  function handleIconClick() {
    // Cycle through states: pending -> inProgress -> completed -> pending
    let nextState: NodeState;
    switch (taskState) {
      case 'pending':
        nextState = 'inProgress';
        break;
      case 'inProgress':
        nextState = 'completed';
        break;
      case 'completed':
        nextState = 'pending';
        break;
      default:
        nextState = 'pending';
    }

    updateTaskState(nextState);
  }

  /**
   * Handle open button click to navigate to task viewer
   */
  async function handleOpenClick(event: MouseEvent) {
    event.preventDefault();
    event.stopPropagation();

    const navigationService = getNavigationService();

    // Regular click: Open in dedicated viewer pane (other pane)
    // Modifier keys provide alternative behaviors
    if (event.metaKey || event.ctrlKey) {
      // Cmd+Click: Open in new tab in source pane (where button was clicked)
      await navigationService.navigateToNode(nodeId, true, sourcePaneId);
    } else {
      // Regular click: Open in dedicated viewer pane (creates new pane if needed)
      // Pass sourcePaneId so it opens in the OTHER pane, not based on focus
      await navigationService.navigateToNodeInOtherPane(nodeId, sourcePaneId);
    }
  }
</script>

<!-- Wrap BaseNode with task-specific styling -->
<div
  class="task-node-wrapper"
  class:task-completed={taskState === 'completed'}
  class:typing={isTyping}
  onmousemove={handleMouseMove}
  role="group"
  aria-label="Task node"
>
  <BaseNode
    {nodeId}
    {nodeType}
    {autoFocus}
    {content}
    {children}
    {editableConfig}
    metadata={taskMetadata}
    {...callbacks}
    onIconClick={handleIconClick}
    onContentChanged={(detail) => {
      handleTypingStart(); // Track typing to hide Open button
      callbacks.onContentChanged?.(detail);
    }}
  />

  <!-- Open button (appears on hover) -->
  <button
    class="task-open-button"
    onclick={handleOpenClick}
    type="button"
    aria-label="Open task in dedicated viewer pane (Cmd+Click for new tab in same pane)"
    title="Open task in viewer"
  >
    open
  </button>
</div>

<style>
  /* Task node wrapper - position relative for absolute button positioning */
  .task-node-wrapper {
    position: relative;
    /* width: 100% handled by parent .node-content-wrapper flex child rule */
  }

  /* Completed task styling following design system */
  .task-completed {
    text-decoration: line-through;
  }

  /* Apply completed styling to the content specifically */
  .task-completed :global(.node__content) {
    text-decoration: line-through;
    opacity: 0.7;
  }

  /* Open button (top-right, appears on hover) */
  .task-open-button {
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
    z-index: 5; /* Below popovers (1001) but above node content */
  }

  /* Show button on hover, but hide while actively typing */
  .task-node-wrapper:hover:not(.typing) .task-open-button {
    opacity: 1;
  }

  /* Hover state for better feedback */
  .task-open-button:hover {
    background: hsl(var(--muted));
  }
</style>
