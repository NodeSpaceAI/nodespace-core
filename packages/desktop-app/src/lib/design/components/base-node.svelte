<!--
  BaseNode - Abstract Core Component (Internal Use Only)

  IMPORTANT: This component should NOT be used directly in application code.
  It serves as the abstract foundation for all node viewers and should only
  be consumed by concrete node viewer implementations like TextNodeViewer.

  Core Features:
  - TextareaController integration for markdown editing (textarea-based)
  - Edit/view mode switching on focus/blur
  - Universal keyboard shortcuts (Enter, Backspace, Cmd+B/I, etc.)
  - Node reference autocomplete system (@-trigger)
  - Base styling and layout for all node types

  Architecture:
  - Abstract Base: Provides core functionality but should not be instantiated directly
  - Concrete Viewers: TextNodeViewer, TaskNodeViewer, etc. wrap this component
  - Plugin System: Registered viewers extend this base with type-specific logic

  Migration Note:
  - Replaced ContentEditableController with TextareaController
  - Single source of truth: textarea.value (no dual representation)
  - Simpler state management and cursor positioning
-->

<script lang="ts">
  import { onMount, onDestroy, untrack, tick, getContext } from 'svelte';
  // import { type NodeType } from '$lib/design/icons'; // Unused but preserved for future use

  import {
    createTextareaController,
    type TextareaControllerEvents,
    type TextareaControllerConfig,
    type TextareaControllerState,
    type TriggerContext
  } from './textarea-controller.svelte.js';
  import { NodeAutocomplete, type NodeResult } from '$lib/components/ui/node-autocomplete';
  import { SlashCommandDropdown } from '$lib/components/ui/slash-command-dropdown';
  import { createLogger } from '$lib/utils/logger';
  import { isActiveTextSelection } from '$lib/utils/text-selection';
  // Use shadcn Calendar component (official date picker pattern)
  import { Calendar } from '$lib/components/ui/calendar';
  import { type DateValue } from '@internationalized/date';
  import {
    SlashCommandService,
    type SlashCommand,
    type SlashCommandContext
  } from '$lib/services/slash-command-service';
  import { getIconConfig, resolveNodeState, type NodeType } from '$lib/design/icons/registry';
  import { backendAdapter } from '$lib/services/backend-adapter';
  import { createMentionTargetNode } from '$lib/services/mention-node-service';
  import { getNodeServices } from '$lib/contexts/node-service-context.svelte';
  import { focusManager } from '$lib/services/focus-manager.svelte';
  import type { Node as NodeData } from '$lib/types/node';
  import { positionCursor } from '$lib/actions/position-cursor';
  import {
    createMockElementForView,
    findCharacterFromClick,
    findViewOffsetFromClick
  } from './cursor-positioning';
  import { mapViewPositionToEditPosition } from '$lib/utils/view-edit-mapper';
  import { extractRenderedText as extractTextWithLineBreaks } from '$lib/utils/rendered-text-offset';
  import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';
  import { getCommentsView } from '$lib/contexts/comments-view-context';
  import { commentsStore } from '$lib/stores/comments.svelte';
  import { selectedDisplayedRange } from '$lib/utils/displayed-text-offset';
  import type { CommentRange } from '$lib/types';
  import CommentSelectionPopover from '$lib/components/comments/comment-selection-popover.svelte';

  // Logger instance for BaseNode component
  const log = createLogger('BaseNode');

  // Props (Svelte 5 runes syntax)
  let {
    nodeId,
    nodeType = $bindable('text'),
    autoFocus = false,
    content = '',
    displayContent,
    children = [],
    editableConfig = {},
    metadata = {},
    customViewContent,
    readonly = false,
    displayContentIsPlaceholder = false,
    onCreateNewNode,
    onIndentNode,
    onOutdentNode,
    onNavigateArrow,
    onContentChanged,
    onNodeTypeChanged,
    onSlashCommandSelected,
    onIconClick,
    onCombineWithPrevious,
    onDeleteNode
  }: NodeCallbackProps & {
    nodeId: string;
    nodeType?: string;
    autoFocus?: boolean;
    content?: string;
    displayContent?: string; // Optional content to display in blur mode (for syntax stripping)
    children?: string[];
    editableConfig?: TextareaControllerConfig;
    metadata?: Record<string, unknown>;
    customViewContent?: import('svelte').Snippet; // Optional override for view mode rendering
    readonly?: boolean; // When true, prevents entering edit mode on click (e.g. title_template nodes)
    displayContentIsPlaceholder?: boolean; // When true, styles displayContent as faint placeholder
  } = $props();

  // Get paneId from Svelte context (set by PaneContent)
  // Falls back to DEFAULT_PANE_ID for backward compatibility (single-pane mode)
  const paneId = getContext<string>('paneId') ?? DEFAULT_PANE_ID;

  // Range comments: the viewer this node is shown in (none outside one), the highlights
  // drawn on its rendered text, and the comment open in that viewer's panel.
  const commentsView = getCommentsView();
  const nodeHighlights = $derived(commentsView ? commentsStore.highlightsOn(nodeId) : undefined);
  const viewHighlights = $derived(
    (nodeHighlights?.highlights ?? []).flatMap((h) =>
      h.highlight ? [{ commentId: h.commentId, start: h.highlight.start, end: h.highlight.end }] : []
    )
  );
  const openCommentId = $derived(
    commentsView
      ? (commentsStore.panel(commentsView.paneId, commentsView.rootId)?.activeCommentId ?? null)
      : null
  );
  // The Comment action offered above text selected in the view, with where it shows.
  let commentOffer = $state<{ selection: CommentRange; x: number; y: number } | null>(null);

  /**
   * After a drag selection inside this node's view, offer to comment on it, when the node
   * takes range comments and its view renders the daemon's displayed text.
   */
  async function offerCommentOnSelection() {
    commentOffer = null;
    const view = viewElement;
    const selection = window.getSelection();
    if (!commentsView || !view || selection === null || selection.rangeCount === 0) return;
    // A copy, so a selection changed while the displayed text is read is not taken for it.
    const range = selection.getRangeAt(0).cloneRange();
    if (!view.contains(range.startContainer) || !view.contains(range.endContainer)) return;
    const box = range.getBoundingClientRect();
    let displayedText: string | null;
    try {
      displayedText = await commentsStore.displayedText(nodeId);
    } catch (error) {
      log.warn('Could not read the displayed text to comment on a selection', error);
      return;
    }
    const now = window.getSelection();
    const unchanged =
      now !== null &&
      now.rangeCount > 0 &&
      now.getRangeAt(0).compareBoundaryPoints(Range.START_TO_START, range) === 0 &&
      now.getRangeAt(0).compareBoundaryPoints(Range.END_TO_END, range) === 0;
    if (displayedText === null || !unchanged) return;
    const selected = selectedDisplayedRange(view, range, displayedText);
    if (!selected) return;
    commentOffer = { selection: selected, x: box.left + box.width / 2, y: box.top };
  }

  function commentOnSelection() {
    if (!commentOffer || !commentsView) return;
    commentsStore.openPanelOnSelection(
      commentsView.paneId,
      commentsView.rootId,
      nodeId,
      commentOffer.selection
    );
    commentOffer = null;
    window.getSelection()?.removeAllRanges();
  }

  // isEditing is now derived from FocusManager (single source of truth)
  // This replaces the old bindable prop approach
  // CRITICAL: Check both nodeId AND paneId to support same node in multiple panes
  let isEditing = $derived(
    focusManager.editingNodeId === nodeId && focusManager.editingPaneId === paneId
  );

  // Derive cursor positioning data for the action (reactive architecture)
  // Only provide cursor data when this node is actively being edited
  let cursorPositionData = $derived(
    isEditing && focusManager.editingNodeId === nodeId ? focusManager.cursorPosition : null
  );

  // Get services from context
  // In test environment, enable mock service to allow autocomplete testing
  // In production, use real service from context
  const services = getNodeServices();

  // DOM element - Svelte bind:this assignment
  let textareaElement = $state<HTMLTextAreaElement | undefined>(undefined);

  // Controller created via factory with reactive prop syncing
  let controller = $state<TextareaControllerState | null>(null);

  // View mode element for rendering markdown
  let viewElement = $state<HTMLDivElement | undefined>(undefined);

  // Autocomplete modal state
  let showAutocomplete = $state(false);
  let autocompletePosition = $state({ x: 0, y: 0 });
  let currentQuery = $state('');
  let autocompleteResults = $state<NodeResult[]>([]);

  // Slash command modal state
  let showSlashCommands = $state(false);
  let slashCommandPosition = $state({ x: 0, y: 0 });
  let currentSlashQuery = $state('');
  let slashCommands = $state<SlashCommand[]>([]);
  let slashCommandService = SlashCommandService.getInstance();

  // Date picker popover state
  let showDatePicker = $state(false);
  let datePickerPosition = $state({ x: 0, y: 0 });
  let selectedCalendarDate = $state<DateValue | undefined>(undefined);

  // Generate mock autocomplete results for TEST ENVIRONMENT ONLY
  // Used only when import.meta.env.VITEST is true
  function generateMockResultsForTests(query: string): NodeResult[] {
    const mockNodes: NodeResult[] = [
      {
        id: 'mock-node-1',
        title: 'Welcome to NodeSpace',
        nodeType: 'text',
        subtitle: 'Getting started with your knowledge management system',
        metadata: '2 days ago'
      },
      {
        id: 'mock-node-2',
        title: 'Project Notes',
        nodeType: 'document',
        subtitle: 'Comprehensive project documentation and meeting notes',
        metadata: '1 week ago'
      },
      {
        id: 'mock-node-3',
        title: 'Task List',
        nodeType: 'task',
        subtitle: 'Important tasks and action items for the current sprint',
        metadata: '3 days ago'
      },
      {
        id: 'mock-node-4',
        title: 'AI Research Chat',
        nodeType: 'ai-chat-native',
        subtitle: 'Conversation about machine learning and AI development',
        metadata: '5 days ago'
      },
      {
        id: 'mock-node-5',
        title: 'User Research Findings',
        nodeType: 'user',
        subtitle: 'Key insights from user interviews and usability testing',
        metadata: '1 week ago'
      },
      {
        id: 'mock-node-6',
        title: 'Search Query Examples',
        nodeType: 'query',
        subtitle: 'Commonly used search patterns and filters',
        metadata: '4 days ago'
      }
    ];

    if (!query.trim()) {
      return mockNodes.slice(0, 4);
    }

    return mockNodes.filter(
      (node) =>
        node.title.toLowerCase().includes(query.toLowerCase()) ||
        (node.subtitle && node.subtitle.toLowerCase().includes(query.toLowerCase()))
    );
  }

  // ============================================================================
  // Date Shortcuts and Formatting Logic
  // ============================================================================

  /**
   * Format a Date object to YYYY-MM-DD string
   */
  function formatDate(date: Date): string {
    // Use local date components to avoid timezone conversion
    const year = date.getFullYear();
    const month = String(date.getMonth() + 1).padStart(2, '0');
    const day = String(date.getDate()).padStart(2, '0');
    return `${year}-${month}-${day}`;
  }

  /**
   * Get date string from shortcut name
   */
  function getDateFromShortcut(shortcut: string): string {
    const today = new Date();

    switch (shortcut) {
      case 'today':
        return formatDate(today);
      case 'tomorrow': {
        const tomorrow = new Date(today);
        tomorrow.setDate(today.getDate() + 1);
        return formatDate(tomorrow);
      }
      case 'yesterday': {
        const yesterday = new Date(today);
        yesterday.setDate(today.getDate() - 1);
        return formatDate(yesterday);
      }
      default:
        return formatDate(today);
    }
  }

  /**
   * Memoized date shortcuts array
   * These are static shortcuts that don't change during component lifecycle
   */
  const DATE_SHORTCUTS: readonly NodeResult[] = [
    { id: 'today', title: 'Today', nodeType: 'date', isShortcut: true },
    { id: 'tomorrow', title: 'Tomorrow', nodeType: 'date', isShortcut: true },
    { id: 'yesterday', title: 'Yesterday', nodeType: 'date', isShortcut: true },
    { id: 'date-picker', title: 'Select date...', nodeType: 'date', isShortcut: true }
  ] as const;

  /**
   * Generate date shortcuts for autocomplete (filtered by query)
   */
  function getDateShortcuts(query: string): NodeResult[] {
    // Filter the memoized shortcuts based on query
    return DATE_SHORTCUTS.filter((shortcut) =>
      shortcut.title.toLowerCase().includes(query.toLowerCase())
    );
  }

  // REMOVED: Autocomplete effect now handled directly by triggerDetected event handler
  // When showAutocomplete changes, the handler calls performRealSearch or generateMockResultsForTests directly

  // REMOVED: Calendar date selection effect
  // Now handled via Calendar's onchange event handler: use a callback pattern
  // The bind:value directive will still work, but we need to handle the selection via event

  // Cache to avoid redundant searches when typing after failed search
  let lastSearchQuery = '';
  let lastSearchHadResults = false;

  // Perform real search using the node manager
  async function performRealSearch(query: string) {
    try {
      // Guard clause: Early return if nodeManager is not available
      if (!services?.nodeManager) {
        autocompleteResults = [];
        return;
      }

      // Get date shortcuts first (always shown)
      const dateShortcuts = getDateShortcuts(query);

      // Only search backend if query is at least 3 characters
      // This prevents unnecessary searches and reduces load
      if (query.length < 3) {
        // Show only date shortcuts for short queries
        autocompleteResults = dateShortcuts;
        lastSearchQuery = ''; // Reset cache when below 3 characters
        lastSearchHadResults = false;
        return;
      }

      // Optimization: Skip search if we're just adding characters to a query that had no results
      // For example: if "abc" returned no results, don't search for "abcd", "abcde", etc.
      // Only applies when extending a query (startsWith), not when modifying it
      if (
        query.length > lastSearchQuery.length &&
        query.startsWith(lastSearchQuery) &&
        !lastSearchHadResults &&
        lastSearchQuery.length >= 3
      ) {
        // Just show date shortcuts, no need to search again
        autocompleteResults = dateShortcuts;
        return;
      }

      // Query backend for mentionable nodes using dedicated mention autocomplete.
      // The backend's mention query decides which nodes are offered (titled,
      // active, of a mentionable type) and filters in SQL.
      const backendResults: NodeData[] = await backendAdapter.mentionAutocomplete(query, 10);

      // Convert to NodeResult format
      // Use title field (markdown-stripped) if available, otherwise fall back to content
      const nodeResults: NodeResult[] = backendResults.map((node: NodeData) => ({
        id: node.id,
        title: node.title || node.content.split('\n')[0] || 'Untitled',
        // Backend ensures valid node types; fallback to 'text' for type safety
        nodeType: (node.nodeType || 'text') as NodeType
      }));

      // Update cache for next search
      lastSearchQuery = query;
      lastSearchHadResults = nodeResults.length > 0;

      // Combine: date shortcuts first, then search results
      autocompleteResults = [...dateShortcuts, ...nodeResults];
    } catch (error) {
      log.error('Search failed:', error);
      autocompleteResults = [];
    }
  }

  // REMOVED: Slash command effect now handled directly by slashCommandDetected event handler

  // Autocomplete event handlers
  async function handleAutocompleteSelect(result: NodeResult) {
    // Handle date picker special case
    if (result.id === 'date-picker') {
      // Capture submenu position if available
      const resultWithPosition = result as NodeResult & {
        submenuPosition?: { x: number; y: number };
      };
      if (resultWithPosition.submenuPosition) {
        datePickerPosition = resultWithPosition.submenuPosition;
      }
      // Keep autocomplete open (it will show the date picker alongside)
      // Just toggle the date picker popover
      showDatePicker = true;
      return;
    }

    // Handle date shortcuts (today, tomorrow, yesterday)
    if (result.isShortcut && result.id !== 'date-picker') {
      const dateStr = getDateFromShortcut(result.id);
      await handleDateSelection(new Date(dateStr));
      return;
    }

    // Handle normal node references
    if (controller) {
      if (result.id === 'new') {
        const newNodeId = await createNewNodeFromMention(result.title);
        if (newNodeId) {
          controller.insertNodeReference(newNodeId, result.title);
        }
      } else {
        controller.insertNodeReference(result.id, result.title);
      }
    }

    // Hide autocomplete and clear state
    showAutocomplete = false;
    currentQuery = '';
    autocompleteResults = [];

  }

  /**
   * Creates a new standalone top-level node from an @mention query
   * Returns the new node ID if successful, null otherwise
   */
  async function createNewNodeFromMention(title: string): Promise<string | null> {
    try {
      if (!services?.nodeManager) {
        return null;
      }

      const newNodeId = await createMentionTargetNode(title);

      // Open the newly created node in a new tab (without focusing it)
      // This allows users to continue working while having the new node ready for later
      const { getNavigationService } = await import('$lib/services/navigation-service');
      const navService = getNavigationService();
      navService.navigateToNode(
        newNodeId,
        true /* openInNewTab */,
        undefined /* sourcePaneId - use current pane */,
        false /* makeTabActive - don't switch focus */
      );

      return newNodeId;
    } catch (error) {
      log.error('Failed to create node:', error);
      return null;
    }
  }

  /**
   * Handle date selection from shortcuts or date picker
   * Date nodes are virtual - they only get persisted when children are added
   * Here we just create the markdown link without database creation
   */
  async function handleDateSelection(date: Date) {
    const dateStr = formatDate(date);
    // Use actual date format (e.g., "January 22, 2026") - not relative ("Today") which would become stale
    const dateTitle = date.toLocaleDateString('en-US', {
      year: 'numeric',
      month: 'long',
      day: 'numeric'
    });

    // Re-enter edit mode if we've lost focus (shouldn't happen with preventDefault, but safety check)
    if (!isEditing && textareaElement) {
      focusManager.focusNode(nodeId, paneId);
      await tick();
    }

    if (controller) {
      // Insert as a node reference with human-readable title (date nodes are virtual, no DB creation needed)
      controller.insertNodeReference(dateStr, dateTitle);
    }

    // Hide date picker and autocomplete
    showDatePicker = false;
    showAutocomplete = false;
    currentQuery = '';
    autocompleteResults = [];
  }

  // Slash command event handlers
  function handleSlashCommandSelect(command: SlashCommand) {
    let finalCursorPosition = 0;

    if (controller) {
      // Execute the command and get the content to insert
      const result = slashCommandService.executeCommand(command);

      // Insert the command content and get the calculated cursor position
      // Skip cursor positioning here since the component will re-render and we'll position via requestNodeFocus
      // Pass the target node type so insertSlashCommand can clean header syntax appropriately
      const calculatedCursorPosition = controller.insertSlashCommand(
        result.content,
        true,
        result.nodeType
      );

      // Use explicit desiredCursorPosition from plugin definition if available,
      // otherwise fall back to calculated position from insertSlashCommand
      finalCursorPosition = result.desiredCursorPosition ?? calculatedCursorPosition;

      // Don't update nodeType locally - let parent handle it to avoid double re-renders
      // The parent (base-node-viewer) will update nodeType via nodeManager and trigger autoFocus
      //
      // ARCHITECTURE: Header level changes are handled by HeaderNode component via $effect
      // TextareaController only detects pattern → header conversion, NOT level changes within headers
      // This separation ensures BaseNode remains node-type agnostic
    }

    // Hide slash commands and clear state first
    showSlashCommands = false;
    currentSlashQuery = '';
    slashCommands = [];

    // Ensure controller knows dropdown is closed immediately to prevent double Enter handling
    if (controller) {
      controller.setSlashCommandDropdownActive(false);
    }

    // Emit event for parent components to handle node type changes
    // This will trigger the component switch, so we don't focus here - let autoFocus handle it
    onSlashCommandSelected?.({
      command: command.id,
      nodeType: command.nodeType,
      cursorPosition: finalCursorPosition // Use plugin's desired position or fallback to calculated
    });
  }

  // Handle icon click events (for task state changes, etc.)
  function handleIconClick(event: MouseEvent | KeyboardEvent) {
    const currentState = resolveNodeState(nodeType as NodeType, undefined, metadata);
    event.stopPropagation(); // Prevent triggering content editable focus

    onIconClick?.({
      nodeId: nodeId,
      nodeType: nodeType,
      currentState: currentState
    });
  }

  // Import structured view mode renderer (avoids {@html} XSS warning)
  import ViewModeRenderer from './view-mode-renderer.svelte';
  // Inline conflict-journal indicator (ADR-068): a derived read of
  // `conflictsStore` — never a stored property — that links into the
  // Conflicts view rather than resolving in a popover. Renders nothing
  // unless this node is named by an open conflict record.
  import ConflictIndicatorBadge from '$lib/components/conflict-indicator-badge.svelte';
  // Controller event handlers
  const controllerEvents: TextareaControllerEvents = {
    contentChanged: (content: string, cursorPosition: number) => {
      // Clear node-type-conversion cursor after first content change
      // This allows normal blur behavior to resume after placeholder promotion is complete
      //
      // Scope to this node: contentChanged is not exclusively driven by a synchronous
      // native 'input' DOM event on this node's own textarea (which would make
      // focusManager.editingNodeId === nodeId a given). TextareaController.insertNodeReference()
      // also calls events.contentChanged() directly, and its caller
      // (handleAutocompleteSelect's "create new node" branch) awaits a real backend round
      // trip before invoking it. If a *different* node's node-type-conversion signal
      // becomes pending during that await, this node's stale post-await callback must not
      // read/clear it - it was never this node's signal to consume.
      if (
        focusManager.editingNodeId === nodeId &&
        focusManager.cursorPosition?.type === 'node-type-conversion'
      ) {
        focusManager.clearCursorPosition();
      }
      onContentChanged?.({ content, cursorPosition });
    },
    focus: () => {
      // Use FocusManager as single source of truth
      // Only update if this node isn't already set as editing
      // (Don't overwrite arrow navigation context set by focusNodeFromArrowNav)
      if (focusManager.editingNodeId !== nodeId) {
        focusManager.focusNode(nodeId, paneId);
      }

      // REMOVED: Don't clear node-type-conversion flag here
      // The flag must remain active until ALL old component blur events have fired
      // Otherwise, the old placeholder's blur event will clear editing state
      // The flag will be cleared after the first content change (typing continues)
    },
    blur: () => {
      // Use FocusManager as single source of truth
      // Only clear editing if THIS node is still the editing node
      // (Don't clear if focus has already moved to another node via arrow navigation)
      // CRITICAL: Don't clear if this is a node type conversion (component is re-mounting)
      untrack(() => {
        const cursorType = focusManager.cursorPosition?.type;
        const isNodeTypeConversion = cursorType === 'node-type-conversion' || cursorType === 'inherited-type';
        if (focusManager.editingNodeId === nodeId && !isNodeTypeConversion) {
          focusManager.clearEditing();
        }
      });

      // Hide autocomplete modal when losing focus
      setTimeout(() => {
        if (showAutocomplete && controller && !controller.isProcessingInput()) {
          showAutocomplete = false;
        }
      }, 50);
    },
    createNewNode: (data) => onCreateNewNode?.(data),
    indentNode: (data) => onIndentNode?.(data),
    outdentNode: (data) => onOutdentNode?.(data),
    navigateArrow: (data) => onNavigateArrow?.(data),
    combineWithPrevious: (data) => onCombineWithPrevious?.(data),
    deleteNode: (data) => onDeleteNode?.(data),
    // @ Trigger System Events
    triggerDetected: (data: {
      triggerContext: TriggerContext;
      cursorPosition: { x: number; y: number };
    }) => {
      currentQuery = data.triggerContext.query;
      autocompletePosition = data.cursorPosition;
      showAutocomplete = true;

      // Notify controller that autocomplete is active
      if (controller) {
        controller.setAutocompleteDropdownActive(true);
      }

      // Use real search if services are available
      if (services?.nodeManager) {
        performRealSearch(currentQuery);
      } else {
        // Fallback to mock results ONLY in test mode when nodeManager is not available
        autocompleteResults = generateMockResultsForTests(currentQuery);
      }
    },
    triggerHidden: () => {
      showAutocomplete = false;
      currentQuery = '';
      autocompleteResults = [];

      // Notify controller that autocomplete is inactive
      if (controller) {
        controller.setAutocompleteDropdownActive(false);
      }
    },
    // Node references are inserted by the controller; no parent consumes the selection
    nodeReferenceSelected: () => {},
    // / Slash Command System Events
    slashCommandDetected: (data: {
      commandContext: SlashCommandContext;
      cursorPosition: { x: number; y: number };
    }) => {
      currentSlashQuery = data.commandContext.query;
      slashCommandPosition = data.cursorPosition;

      // REMOVED: Effect that watched showSlashCommands - now call directly
      slashCommands = slashCommandService.filterCommands(currentSlashQuery);

      showSlashCommands = true;

      // Notify controller that slash command dropdown is active
      if (controller) {
        controller.setSlashCommandDropdownActive(true);
      }
    },
    slashCommandHidden: () => {
      showSlashCommands = false;
      currentSlashQuery = '';
      slashCommands = [];

      // Notify controller that slash command dropdown is inactive
      if (controller) {
        controller.setSlashCommandDropdownActive(false);
      }
    },
    slashCommandSelected: (data: {
      command: {
        content: string;
        nodeType: string;
        headerLevel?: number;
      };
    }) => {
      // This is handled directly in handleSlashCommandSelect
      // Validate data structure for interface compatibility
      if (data?.command?.content !== undefined) {
        // Interface validation passed
      }
    },
    directSlashCommand: (data: { command: string; nodeType: string; cursorPosition?: number }) => {
      // Handle direct slash command typing by simulating dropdown selection

      // Emit the same event that dropdown selection emits, including cursor position
      onSlashCommandSelected?.({
        command: data.command,
        nodeType: data.nodeType,
        cursorPosition: data.cursorPosition
      });
    },
    // Node Type Conversion Events
    nodeTypeConversionDetected: (data: {
      nodeId: string;
      newNodeType: string;
      cleanedContent: string;
      cursorPosition: number;
    }) => {
      // Don't dispatch contentChanged here - it causes Svelte 5 state_unsafe_mutation error
      // The cleaned content is passed in nodeTypeChanged event and handled by parent
      onNodeTypeChanged?.({
        nodeType: data.newNodeType,
        cleanedContent: data.cleanedContent,
        cursorPosition: data.cursorPosition
      });
    }
  };

  // Initialize controller via factory (uses runes for reactive prop syncing)
  // Factory eliminates need for manual content/config sync effects
  onMount(() => {
    controller = createTextareaController(
      () => textareaElement,
      () => nodeId,
      () => nodeType,
      () => paneId,
      () => content,
      () => editableConfig,
      controllerEvents
    );
  });

  onDestroy(() => {
    if (controller) {
      controller.destroy();
    }
  });

  // Watch for element initialization to call controller.initialize()
  // CRITICAL: Use untrack for content to prevent re-running on content changes
  // Content updates are handled by the factory's reactive effect in textarea-controller.svelte.ts
  $effect(() => {
    const element = textareaElement;
    if (element && controller) {
      const shouldFocus = autoFocus || isEditing;
      // Initialize controller with content - this sets nodeTypeSetViaPattern flag
      // for non-text nodes if content matches the pattern
      // Use untrack to read content without creating a dependency
      const initialContent = untrack(() => content);
      controller.initialize(initialContent, shouldFocus);
    }
  });

  // AutoFocus on mount: When a node mounts with autoFocus=true, set it as the editing node
  // This is the standard Svelte pattern - request focus when component mounts
  onMount(() => {
    if (autoFocus) {
      focusManager.focusNode(nodeId, paneId);
    }
  });

  // ============================================================================
  // Autocomplete Modal Event Handlers
  // ============================================================================

  function handleAutocompleteClose(): void {
    showAutocomplete = false;
    currentQuery = '';

    if (controller) {
      controller.focus();
    }
  }

  function handleSlashCommandClose(): void {
    showSlashCommands = false;
    currentSlashQuery = '';

    // Return focus to the content editable element
    if (controller) {
      controller.focus();
    }
  }

  // ============================================================================
  // Utility Functions
  // ============================================================================

  // Compute CSS classes
  const containerClasses = $derived(
    ['node', `node--${nodeType}`, children.length > 0 && 'node--has-children']
      .filter(Boolean)
      .join(' ')
  );

  // REACTIVITY FIX: Create reactive derived state for icon configuration
  // This ensures template re-renders when nodeType changes
  const iconConfig = $derived(getIconConfig(nodeType as NodeType));
  const nodeState = $derived(resolveNodeState(nodeType as NodeType, undefined, metadata));
  const hasChildren = $derived(children.length > 0);

  // Note: Semantic classes handled internally by Icon component
</script>

<div class={containerClasses} data-node-id={nodeId}>
  <!-- Node indicator -->
  <div
    class="node__indicator"
    onclick={handleIconClick}
    onkeydown={(e) => e.key === 'Enter' && handleIconClick(e)}
    role="button"
    tabindex="0"
    aria-label="Toggle node state"
  >
    {#if iconConfig}
      <div class={iconConfig.semanticClass}>
        {#snippet iconComponent()}
          {@const IconComponent = iconConfig.component}
          <IconComponent
            size={20}
            state={iconConfig.hasState ? nodeState : undefined}
            hasChildren={iconConfig.hasRingEffect ? hasChildren : undefined}
            color={iconConfig.colorVar}
          />
        {/snippet}
        {@render iconComponent()}
      </div>
    {:else}
      <!-- Fallback for unrecognized node types -->
      <div class="node-icon">
        <div class="text-circle"></div>
      </div>
    {/if}
  </div>

  <!-- Content area: textarea for editing, div for viewing -->
  {#if isEditing && !readonly}
    <textarea
      bind:this={textareaElement}
      use:positionCursor={{ data: cursorPositionData, controller }}
      class="node__content node__content--textarea"
      id="textarea__{paneId}__{nodeId}"
      rows="1"
      tabindex="0"
    ></textarea>
  {:else}
    <div
      bind:this={viewElement}
      class="node__content node__content--view"
      class:node__content--readonly={readonly}
      class:node__content--placeholder={displayContentIsPlaceholder}
      id="view__{paneId}__{nodeId}"
      tabindex="0"
      onclick={(e) => {
        if (readonly) return; // title_template nodes are not editable inline
        // A click that ends a text drag-selection must NOT focus/collapse it —
        // that's how cross-node prose selection is copied. A genuine click leaves
        // the selection collapsed at the caret; a drag leaves a non-empty range.
        // Only the collapsed case proceeds to click-to-edit-at-position. A selection
        // inside this one node is offered a comment.
        if (isActiveTextSelection(window.getSelection())) {
          void offerCommentOnSelection();
          return;
        }

        // A click on a range comment's highlight (not on a link inside it) opens its
        // comment instead of editing.
        const target = e.target instanceof Element ? e.target : null;
        const highlight = target?.closest('mark[data-comment-id]');
        if (commentsView && highlight instanceof HTMLElement && !target?.closest('a')) {
          commentsStore.openPanel(
            commentsView.paneId,
            commentsView.rootId,
            nodeId,
            highlight.dataset.commentId ?? null
          );
          return;
        }

        // Get the actual rendered text from the view element
        // This is what the user sees (syntax stripped by markdown renderer)
        // IMPORTANT: We need to preserve line breaks from <br> tags
        const viewText = extractTextWithLineBreaks(viewElement!);

        // Find character position in VIEW content. Native caret hit-testing on
        // the live, already-rendered element is the primary path — cost is
        // independent of content length, since the browser already computed
        // this layout to paint the element. Fall back to a bounded mock-span
        // search only when native hit-testing isn't available (e.g. an
        // environment without caretRangeFromPoint, or a hit point that lands
        // outside the view element).
        let viewPosition = findViewOffsetFromClick(viewElement!, e.clientX, e.clientY);
        if (viewPosition === null) {
          // getBoundingClientRect (both the view element's and the mock's) is
          // always viewport-relative, so the click coordinates compared
          // against it must be too — clientX/clientY, matching the native
          // path above, not pageX/pageY (which include scroll offset).
          const clickX = e.clientX;
          const clickY = e.clientY;
          const mockElement = createMockElementForView(viewElement!, viewText, {
            x: clickX,
            y: clickY
          });
          const mockRect = mockElement.getBoundingClientRect();
          const fallbackResult = findCharacterFromClick(mockElement, clickX, clickY, {
            left: mockRect.left,
            top: mockRect.top,
            width: mockRect.width,
            height: mockRect.height
          });
          mockElement.remove();
          viewPosition = fallbackResult.index;
        }

        // Map view position → edit position (accounting for syntax)
        const editPosition = mapViewPositionToEditPosition(
          viewPosition,
          viewText, // View content (actual rendered text)
          content // Edit content (with syntax)
        );

        // Set focus with cursor position via FocusManager
        focusManager.focusNodeAtPosition(nodeId, editPosition, paneId);
      }}
      onkeydown={async (e) => {
        if (readonly) {
          if (e.key === 'Enter') {
            // On readonly nodes (e.g. title_template entities): create a new empty
            // text node below this one so the user can keep typing, and open the
            // entity in the other pane so they can fill in its properties.
            e.preventDefault();
            onCreateNewNode?.({
              afterNodeId: nodeId,
              nodeType: 'text',
              currentContent: content,
              newContent: ''
            });
          }
          return;
        }
        if (e.key === 'Enter' || e.key === ' ') {
          // Use FocusManager instead of directly setting isEditing
          focusManager.focusNode(nodeId, paneId);
          // Wait for the reactive DOM update (view div -> textarea swap) to land before
          // focusing, instead of a setTimeout(0) macrotask. A macrotask defer loses the
          // race against a fast-following keystroke, which has nothing focused to land
          // on and gets silently dropped; tick() resolves on the next microtask, which
          // always runs before the browser dispatches that next keydown.
          await tick();
          controller?.focus();
        }
      }}
      role="textbox"
      aria-multiline="true"
      aria-readonly="true"
    >{#if customViewContent}
        {@render customViewContent()}
      {:else}
        <ViewModeRenderer
          {content}
          {displayContent}
          disableMarkdown={metadata?.disableMarkdown === true}
          enableBlockElements={metadata?.enableBlockElements === true}
          numberedLines={metadata?.numberedLines === true}
          displayedText={nodeHighlights?.displayedText ?? null}
          highlights={viewHighlights}
          activeCommentId={openCommentId}
        />
      {/if}</div>
  {/if}

  {#if commentOffer}
    <CommentSelectionPopover
      x={commentOffer.x}
      y={commentOffer.y}
      oncomment={commentOnSelection}
      onclose={() => (commentOffer = null)}
    />
  {/if}

  <ConflictIndicatorBadge {nodeId} />
</div>

<!-- Professional Node Autocomplete Component -->
<NodeAutocomplete
  position={autocompletePosition}
  query={currentQuery}
  results={autocompleteResults}
  visible={showAutocomplete}
  onselect={handleAutocompleteSelect}
  onclose={handleAutocompleteClose}
/>

<!-- Slash Command Dropdown Component -->
<SlashCommandDropdown
  position={slashCommandPosition}
  query={currentSlashQuery}
  commands={slashCommands}
  visible={showSlashCommands}
  onselect={handleSlashCommandSelect}
  onclose={handleSlashCommandClose}
/>

<!-- Date Picker Component (positioned as submenu relative to "Select date" item) -->
{#if showDatePicker}
  <div
    role="dialog"
    aria-label="Date picker. Use arrow keys to navigate, Enter to select, Escape to close"
    aria-modal="true"
    tabindex="-1"
    style="position: fixed; left: {datePickerPosition.x}px; top: {datePickerPosition.y}px; z-index: 1001; background: hsl(var(--popover)); border: 1px solid hsl(var(--border)); border-radius: var(--radius); box-shadow: 0 4px 6px -1px rgb(0 0 0 / 0.1), 0 2px 4px -2px rgb(0 0 0 / 0.1); padding: 0;"
    onmousedown={(e) => {
      // Standard UI pattern: Prevent blur when interacting with popovers/dropdowns
      // This maintains edit mode while selecting from the calendar
      // Same pattern used in NodeAutocomplete (line 262)
      e.preventDefault();
      e.stopPropagation();
    }}
  >
    <Calendar
      type="single"
      bind:value={selectedCalendarDate}
      onValueChange={(date) => {
        if (date) {
          const { year, month, day } = date;
          const jsDate = new Date(year, month - 1, day);
          handleDateSelection(jsDate);
        }
        selectedCalendarDate = undefined;
      }}
    />
  </div>
{/if}

<style>
  .node {
    position: relative;
    padding: 0.25rem;
    padding-left: calc(
      var(--circle-offset, 26px) + var(--circle-diameter, 20px) + var(--circle-text-gap, 8px)
    ); /* Dynamic: circle position + circle width + gap */
    width: 100%;
    box-sizing: border-box; /* Include padding in width calculation */
    /*
      Circle positioning system using CSS-first dynamic calculation

      MATHEMATICAL FOUNDATION:
      The circle needs to be positioned at the visual center of the first line of text.

      Formula: containerPaddingPx + (fontSize × 0.75)
      - containerPaddingPx = 0.25rem (top padding of .node container)
      - 0.75 coefficient empirically calibrated for optical text center

      DERIVATION:
      1. Line-height creates vertical space above/below text (descenders/ascenders)
      2. Visual center of text is 75% of font-size from container top
      3. This accounts for typical font metrics (baseline, x-height, cap-height)
      4. Works consistently across different line-heights and font sizes

      BROWSER COMPATIBILITY:
      - CSS custom properties: IE 11+ (95%+ browser support)
      - CSS calc(): IE 9+ (98%+ browser support)
      - Graceful fallback to 1.05rem for older browsers
    */

    /* Default values for normal text - dynamic font-responsive alignment */
    --line-height: 1.5;
    --font-size: 1rem;
    /* Note: --icon-vertical-position is defined globally in app.css */
  }

  .node__indicator {
    position: absolute;
    left: var(--circle-offset, 26px); /* Dynamic circle positioning */
    /* Use shared CSS variable for vertical position - single source of truth */
    top: var(--icon-vertical-position);
    transform: translate(-50%, -50%); /* Center icon on coordinates */
    width: var(--circle-diameter, 20px); /* Dynamic circle size */
    height: var(--circle-diameter, 20px); /* Dynamic circle size */
    display: flex;
    align-items: center;
    justify-content: center;
    /* No transition - position updates should be instant */
  }

  /* Design system semantic classes for icon containers */
  .node-icon,
  .task-icon,
  .ai-icon {
    /* Classes applied dynamically based on node type */
    /* Base styling inherited from .node__indicator */
    position: relative;
  }

  .node__content {
    flex: 1;
    min-height: 1.25rem;
    padding: 0;
    border: none;
    border-radius: 0;
    background: transparent;
    font-family: inherit;
    font-size: 1rem;
    line-height: 1.5; /* Unified line-height: 16px * 1.5 = 24px (prevents layout shift between modes) */
    color: hsl(var(--foreground));
    outline: none;
    white-space: pre-wrap;
    word-wrap: break-word;
    box-sizing: border-box; /* Match textarea box model to prevent subpixel shifts */
    transform: translateZ(0); /* Force GPU rendering for pixel-perfect positioning */
  }

  .node__content--textarea {
    /* Textarea-specific styles */
    resize: none;
    overflow: hidden;
    width: 100%;
    /* Explicitly set line-height to match view div */
    line-height: 1.5;
    box-sizing: border-box;
    /* Match view div display to prevent layout shift */
    display: block;
    /* Always maintain min-height to match empty view divs (line-height) */
    min-height: 1.5rem;
  }

  .node__content--view {
    /* View mode styles */
    cursor: text;
    /* Override flex-basis to take full available width, not just content size */
    flex: 1 1 100%;
  }

  .node__content--readonly {
    cursor: default;
    user-select: text;
  }

  .node__content--placeholder {
    color: hsl(var(--muted-foreground) / 0.5);
    font-style: italic;
  }

  .node__content:empty,
  .node__content--view:empty {
    /* Ensure empty nodes maintain their height and are clickable */
    /* Use line-height (24px / 1.5rem) to match textarea's single-line height */
    min-height: 1.5rem;
    cursor: text;
  }

  /* Markdown formatting styles */
  :global(.markdown-bold) {
    font-weight: 700;
    /* Make bold more visible in monospace */
    text-shadow: 0.5px 0 0 currentColor;
  }

  :global(.markdown-italic) {
    font-style: italic;
  }

  :global(.markdown-underline) {
    text-decoration: underline;
  }

  :global(.markdown-code-inline) {
    /* Current inline code styling (used by marked-config.ts) */
    /* Matches code-block styling for consistency */
    background: hsl(var(--muted));
    padding: 0.125rem 0.25rem;
    border-radius: var(--radius);
    font-family: 'SF Mono', Monaco, 'Cascadia Code', 'Roboto Mono', Consolas, monospace;
    font-size: 0.875rem;
  }

  /* Node colors now managed globally in app.css - Subtle Tint System */
</style>
