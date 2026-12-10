<!--
  BaseNodeViewer - Container that manages a collection of nodes
  Handles node creation, deletion, and organization

  Now uses NodeServiceContext to provide @ autocomplete functionality
  to all TextNode components automatically via proper inheritance.
-->

<script lang="ts">
import { canHaveChild, isA } from '$lib/types/core-node-types';
  import { onMount, onDestroy, getContext, tick } from 'svelte';
  import { htmlToMarkdown } from '$lib/utils/markdown.js';
  import BacklinksPanel from '$lib/design/components/backlinks-panel.svelte';
  import HeaderInput from '$lib/design/components/header-input.svelte';
  import GenericSchemaForm from '$lib/components/schema/generic-schema-form.svelte';
  import NodeRow from '$lib/design/components/node-row.svelte';
  import CommentCountButton from '$lib/components/comments/comment-count-button.svelte';
  import CommentsConnector from '$lib/components/comments/comments-connector.svelte';
  import CommentsPanel from '$lib/components/comments/comments-panel.svelte';
  import { setCommentsView } from '$lib/contexts/comments-view-context';
  import { commentsStore, countThreads } from '$lib/stores/comments.svelte';
  import { createLogger } from '$lib/utils/logger';

  // Logger instance for BaseNodeViewer component
  const log = createLogger('BaseNodeViewer');
  // Plugin registry provides all node components dynamically
  import { pluginRegistry } from '$lib/plugins/plugin-registry';
  import type { SchemaFormComponent } from '$lib/plugins/types';
  import { getNodeServices } from '$lib/contexts/node-service-context.svelte';
  import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
  import { buildCrossNodeCopy } from '$lib/utils/cross-node-copy';
  import { focusManager } from '$lib/services/focus-manager.svelte';
  import { NodeExpansionCoordinator } from '$lib/services/node-expansion-coordinator';
  import { structureTree as reactiveStructureTree } from '$lib/stores/reactive-structure-tree.svelte';
  import type { Node } from '$lib/types';
  import type { Snippet } from 'svelte';
  import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';
  import { getViewerId, saveScrollPosition, getScrollPosition } from '$lib/stores/scroll-state';
  import { onDaemonReconnect } from '$lib/services/daemon-status';
  import { onWatchCatchUp } from '$lib/services/event-catch-up';
  import { NodeComponentLoader } from '$lib/design/components/node-component-loader.svelte';
  import { SchemaFormLoader } from '$lib/design/components/schema-form-loader.svelte';
  import {
    computeHeaderDisplayValue,
    rendersAsEntityRow
  } from '$lib/design/components/node-type-predicates';
  import { updateSchemaField } from '$lib/design/components/schema-field-update';
  import { normalizeCodeBlockContent } from '$lib/design/components/fallback-node-render';
  import { blankRowNode, outlineChildIds } from '$lib/design/components/row-node-read';
  import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
  import type {
    ContentChangedDetail,
    NodeTypeChangedDetail,
    SlashCommandSelectedDetail,
    CreateNewNodeDetail,
    NavigateArrowDetail,
    TaskStateChangedDetail,
    CombineWithPreviousDetail,
    DeleteNodeDetail
  } from '$lib/design/components/node-row-types';

  // Get paneId from context (set by PaneContent)
  const paneId = getContext<string>('paneId') ?? DEFAULT_PANE_ID;

  // Props
  let {
    header,
    nodeId = null,
    /**
     * Tab identifier for this viewer instance.
     * Combined with paneId (from context) to create a unique scroll position identifier.
     * Each tab+pane combination maintains independent scroll state, allowing the same
     * document to be viewed in multiple panes with different scroll positions.
     * @default 'default'
     */
    tabId = 'default',
    onNodeNotFound
  }: {
    header?: Snippet;
    nodeId?: string | null;
    tabId?: string;
    onNodeIdChange?: (_nodeId: string) => void; // In type for interface, not used by BaseNodeViewer
    onNodeNotFound?: () => void;
  } = $props();

  // Get nodeManager from shared context
  const services = getNodeServices();
  if (!services) {
    throw new Error(
      'NodeServices not available. Make sure base-node-viewer is wrapped in NodeServiceContext.'
    );
  }

  const nodeManager = services.nodeManager;

  // Lazy component + schema-form loaders (reactive $state lives in these instances)
  const nodeLoader = new NodeComponentLoader();
  const schemaFormLoader = new SchemaFormLoader();

  // Cancellation flag to prevent database writes after component unmounts
  let isDestroyed = false;

  // Placeholder promotion flag - blocks new placeholder creation during async promotion window
  // Prevents race condition where promotion triggers reactive effects before updates complete
  let isPromoting = $state(false);

  // Stable placeholder ID - cached outside reactive system to avoid mutations during derived evaluation
  // Eliminated $effect by using a non-reactive cache variable
  // The ID is created lazily when first needed and reset when placeholder is promoted
  let cachedPlaceholderId: string | null = null;

  /**
   * Get or create a stable placeholder ID
   * Uses lazy initialization - creates ID on first access, reuses on subsequent accesses
   * Call resetPlaceholderId() when placeholder is promoted to ensure fresh ID next time
   */
  function getOrCreatePlaceholderId(): string {
    if (!cachedPlaceholderId) {
      cachedPlaceholderId = globalThis.crypto.randomUUID();
    }
    return cachedPlaceholderId;
  }

  /**
   * Reset the cached placeholder ID (called when placeholder is promoted to real node)
   * This ensures a fresh ID is generated for the next placeholder
   */
  function resetPlaceholderId(): void {
    cachedPlaceholderId = null;
  }

  // The id of the viewer-local placeholder row, or null when the page has rows of its own.
  // The placeholder is not in sharedNodeStore until it gets content; rows read it through
  // readRowNode (row-node-read.ts), which is the one place that says what a placeholder is.
  // The id is created lazily instead of in an $effect.
  const placeholderId = $derived.by<string | null>(() =>
    shouldShowPlaceholder ? getOrCreatePlaceholderId() : null
  );

  // Track the viewed node reactively for schema form display
  // The store's nodes are a SvelteMap, so getNode() tracks at per-node granularity.
  const currentViewedNode = $derived.by(() => {
    return nodeId ? sharedNodeStore.getNode(nodeId) : null;
  });

  // Scroll position tracking
  // Reference to the scroll container element
  let scrollContainer: HTMLElement | null = $state(null);
  // The viewer's outer element, which holds the node area and the Comments panel
  let viewerElement: HTMLElement | null = $state(null);

  // Rows show their comment count and open this viewer's Comments panel on themselves.
  // nodeId is fixed for the component's life ({#key} in pane-content).
  const commentsRootId = (() => nodeId)();
  if (commentsRootId) setCommentsView({ rootId: commentsRootId, paneId });
  // Generate unique viewer ID for this viewer instance
  // Use IIFE to capture props at initialization and avoid Svelte state_referenced_locally warning
  // ViewerId is computed once at component creation - this is intentional one-time capture
  // Includes nodeId to ensure each node has its own scroll position, even when
  // navigating between nodes in the same tab
  const viewerId = (() => getViewerId(nodeId ?? 'default', tabId, paneId))();

  // Track if the viewer header input is being edited (for view/edit mode display)
  let isHeaderBeingEdited = $state(false);

  // While the header is being edited the node's name is being typed, so a
  // skill's close skills stay hidden until it loses focus (skillComparisons).
  // The node is the one the edit began on; a viewer closed mid-edit never
  // reports its blur, so it ends the edit as it goes.
  const headerEditKey = `viewer-header-${paneId}`;
  let headerEditNodeId: string | null = null;

  function beginHeaderEdit() {
    if (!nodeId) return;
    headerEditNodeId = nodeId;
    skillComparisons.beginEditing(nodeId, headerEditKey);
  }

  function endHeaderEdit() {
    if (!headerEditNodeId) return;
    skillComparisons.endEditing(headerEditNodeId, headerEditKey);
    headerEditNodeId = null;
  }

  onDestroy(endHeaderEdit);

  /** A visible row: only its id and how deep it sits. The node itself is read by id. */
  type OutlineRow = { id: string; depth: number };

  // The last rows derived, kept so an unchanged list is returned as the same array: a content
  // edit changes no id or depth, and the rows below keep their props instead of re-rendering.
  let previousRows: OutlineRow[] = [];

  /**
   * Visible rows (id and depth) from the structure tree and each child's expanded state.
   * Depth is the tree depth below the viewed node.
   */
  const visibleRows = $derived.by<OutlineRow[]>(() => {
    if (!nodeId) return [];

    function flatten(parentId: string, depth: number, result: OutlineRow[]): OutlineRow[] {
      for (const id of outlineChildIds(parentId)) {
        if (!sharedNodeStore.hasNode(id)) continue;
        result.push({ id, depth });
        // Children are shown while the row is expanded (expanded by default)
        if (nodeManager.getUIState(id)?.expanded ?? true) {
          flatten(id, depth + 1, result);
        }
      }
      return result;
    }

    const rows = flatten(nodeId, 0, []);
    const unchanged =
      rows.length === previousRows.length &&
      rows.every((row, i) => row.id === previousRows[i].id && row.depth === previousRows[i].depth);
    if (!unchanged) previousRows = rows;
    return previousRows;
  });

  // ============================================================================
  // Load children on component mount
  // ============================================================================
  // NOTE: This component is recreated via {#key} when nodeId changes (see pane-content.svelte)
  // So onMount runs fresh for each nodeId, eliminating the need for a reactive effect
  // ============================================================================

  onMount(() => {
    // Restore previously loaded node components from the registry's persistent cache.
    nodeLoader.seedFromRegistry();

    // Set up scroll position management
    // Restore scroll position when viewer becomes active
    let scrollCleanup: (() => void) | null = null;

    if (scrollContainer) {
      const savedPosition = getScrollPosition(viewerId);
      // Use requestAnimationFrame to ensure DOM is ready
      requestAnimationFrame(() => {
        if (scrollContainer) {
          scrollContainer.scrollTop = savedPosition;
        }
      });

      // Set up scroll position saving
      const handleScroll = () => {
        if (scrollContainer) {
          saveScrollPosition(viewerId, scrollContainer.scrollTop);
        }
      };

      scrollContainer.addEventListener('scroll', handleScroll, { passive: true });

      // Cross-node copy: a text selection spanning more than one node
      // copies the underlying source markdown (clipped to the selection, nesting
      // preserved as indentation) instead of the browser default (stripped,
      // boundary-less rendered text). Single-node selections fall through to
      // native copy. The `copy` event bubbles to this container from the node
      // that holds the selection.
      const container = scrollContainer;
      const handleCopy = (event: ClipboardEvent) => {
        const depths = new Map(visibleRows.map((row) => [row.id, row.depth]));
        const markdown = buildCrossNodeCopy({
          selection: typeof window !== 'undefined' ? window.getSelection() : null,
          root: container,
          resolveNode: (id) => {
            const node = sharedNodeStore.getNode(id);
            if (!node) return null;
            return { content: node.content, depth: depths.get(id) ?? 0 };
          }
        });
        if (markdown === null) return; // leave native copy behavior untouched
        event.preventDefault();
        event.clipboardData?.setData('text/plain', markdown);
      };

      scrollContainer.addEventListener('copy', handleCopy);

      // Store cleanup function
      scrollCleanup = () => {
        if (scrollContainer) {
          scrollContainer.removeEventListener('scroll', handleScroll);
          scrollContainer.removeEventListener('copy', handleCopy);
        }
      };
    }

    if (!nodeId) {
      // currentViewedNode is now $derived - no manual assignment needed
      return scrollCleanup || undefined;
    }

    // Capture into a const so the closures below retain the narrowed
    // (non-null) type even though `nodeId` is a mutable prop.
    const currentNodeId = nodeId;
    let loadFailed = false;

    async function loadAndSettle(forceRefresh = false) {
      try {
        // Load children asynchronously
        // Note: loadChildrenForParent has internal cache checking, so this is efficient
        await loadChildrenForParent(currentNodeId, forceRefresh);
        loadFailed = false;

        // CRITICAL: Prevent state updates after component destruction
        if (isDestroyed) {
          return;
        }

        // Check if node exists after loading
        const node = sharedNodeStore.getNode(currentNodeId);
        if (!node) {
          log.warn(`Node ${currentNodeId} not found — closing stale tab`);
          onNodeNotFound?.();
          return;
        }

        // Preload type-specific schema form for viewed node if available
        // This triggers lazy loading of TaskSchemaForm, PersonSchemaForm, etc.
        if (node.nodeType) {
          // Reset generic schema when navigating to a different node
          schemaFormLoader.resetGenericSchema();
          schemaFormLoader.loadForm(node.nodeType);
        }

        // Tab title is derived directly from node data by tab-system.svelte's
        // computeTabTitle — no push needed here.
      } catch (error) {
        loadFailed = true;
        log.error('Failed to load children:', error);
      }
    }

    // Load children asynchronously (non-blocking)
    loadAndSettle();

    // If the initial load failed (e.g. daemon still starting up), retry once
    // the daemon reconnects instead of leaving this viewer permanently empty.
    const unsubscribeReconnect = onDaemonReconnect(() => {
      if (isDestroyed || !loadFailed) return;
      loadAndSettle(true);
    });

    // The watch stream reopened, so events may have been missed: re-read the
    // page so it matches the database without being closed.
    const unsubscribeCatchUp = onWatchCatchUp(() => {
      if (isDestroyed) return;
      loadAndSettle(true);
    });

    // Read every comment under the viewed node, shared with other viewers of it.
    const detachComments = commentsRootId ? commentsStore.attach(commentsRootId) : null;

    // Return cleanup function
    return () => {
      unsubscribeReconnect();
      unsubscribeCatchUp();
      scrollCleanup?.();
      detachComments?.();
    };
  });

  /** Header value shown in view mode (not focused) — see computeHeaderDisplayValue. */
  let headerDisplayValue = $derived(
    computeHeaderDisplayValue(currentViewedNode, schemaFormLoader.hasTitleTemplate)
  );

  /**
   * Handle header content changes (for default editable header).
   * Persists to database; the tab title updates automatically since tab-system.svelte
   * derives it from sharedNodeStore, which nodeManager.updateNodeContent writes to
   * synchronously (titles are computed, never pushed).
   */
  function handleHeaderInput(newValue: string) {
    if (nodeId) {
      try {
        nodeManager.updateNodeContent(nodeId, newValue);
      } catch (error) {
        log.error('Failed to update header content:', error);
        // TODO: Show user-facing error notification via toast/notification system
      }
    }
  }

  // BaseNodeViewer has no $effect blocks watching derived state. Persistence is
  // event-driven instead:
  //
  // 1. Content changes: on:contentChanged → nodeManager.updateNodeContent()
  //    → sharedNodeStore.updateNode() → PersistenceCoordinator (debounced)
  //
  // 2. New nodes (placeholder promotion): on:contentChanged → sharedNodeStore.setNode()
  //    → PersistenceCoordinator (immediate for new nodes via isNewNode check)
  //
  // 3. Node deletions: handleCombineWithPrevious/handleDeleteNode
  //    → nodeManager.combineNodes() → sharedNodeStore.deleteNode()

  /**
   * Helper function to promote the viewer-local placeholder to a real node: the blank
   * placeholder node (row-node-read.ts) with the content and/or type the user gave it.
   *
   * @param placeholderRowId - The placeholder row's id
   * @param parentNodeId - The parent node ID
   * @param overrides - Content and/or nodeType to override from the blank node
   * @returns Promoted node with core properties only
   */
  function promotePlaceholderToNode(
    placeholderRowId: string,
    parentNodeId: string,
    overrides: { content?: string; nodeType?: string }
  ): Node {
    // parentId is derived from structureTree at CREATE time (persistence path calls getParentId).
    // IMPORTANT: Caller MUST call reactiveStructureTree.addChild({ parentId: parentNodeId, ... })
    // BEFORE the setNode persistence debounce fires so getParentId returns the correct parent.
    log.debug(
      `[promotePlaceholder] promoting ${placeholderRowId.substring(0, 8)} under parent ${parentNodeId.substring(0, 8)}`
    );
    const blank = blankRowNode(placeholderRowId);
    return {
      ...blank,
      nodeType: overrides.nodeType ?? blank.nodeType,
      content: overrides.content ?? blank.content
    };
  }

  async function loadChildrenForParent(nodeId: string, forceRefresh = false) {
    try {
      // OPTIMIZATION: loadChildrenTree fetches parent + children in ONE call
      // No need for separate getNode() call - eliminates redundant HTTP round-trip

      // Cache-first loading strategy: Check cache before hitting database (unless force refresh)
      let allNodes: Node[];

      if (!forceRefresh) {
        const cached = sharedNodeStore.getNodesForParent(nodeId);
        if (cached && cached.length > 0) {
          // Cache hit - use immediately (no database call!)
          allNodes = cached;
        } else {
          // Cache miss - fetch from database
          // Use loadChildrenTree which returns nested structure AND registers
          // parent-child edges in structureTree (critical for expand control visibility)
          // NOTE: This also loads the parent node internally (single HTTP call)
          allNodes = await sharedNodeStore.loadChildrenTree(nodeId);
        }
      } else {
        // Force refresh - bypass cache and fetch from database
        allNodes = await sharedNodeStore.loadChildrenTree(nodeId);
      }

      // Preload components for any node types not already cached (event-driven, no effects)
      const uniqueTypes = [...new Set(allNodes.map((n) => n.nodeType))];
      for (const nodeType of uniqueTypes) {
        if (!nodeLoader.has(nodeType)) {
          nodeLoader.load(nodeType);
        }
      }

      // Check if we have any nodes at all (reuse allNodes - no redundant cache check needed)
      if (allNodes.length === 0) {
        // No persisted children - create initial placeholder if needed
        // Note: We already checked cache/DB above, so if allNodes is empty, no persisted children exist
        // No children at all - placeholder will be created automatically by the placeholderId derived
        // Removed manual ID creation - getOrCreatePlaceholderId() handles it lazily
        // Focus is handled by BaseNode's onMount when autoFocus=true
        // DON'T call initializeNodes() - keep placeholder completely viewer-local!
      } else {
        // Real children exist - initialize with ALL nodes
        nodeManager.initializeNodes(allNodes, {
          expanded: true,
          autoFocus: false,
          inheritHeaderLevel: 0,
          // A refresh of an open page keeps what the person expanded or collapsed.
          keepUiState: forceRefresh
        });
      }

      // CRITICAL FIX: Register viewer with expansion coordinator AFTER nodes are loaded AND initialized
      // This ensures restoration can find the nodes instead of skipping them all
      // Must be inside try block (not finally) to ensure initializeNodes() has completed
      // Only register once per viewer instance (coordinator handles re-registration gracefully)
      NodeExpansionCoordinator.registerViewer(tabId, nodeManager);
    } catch (error) {
      log.error(`Failed to load children for parent: ${nodeId}`, error);
    }
  }

  // Focus a node with the cursor at `position`
  function requestNodeFocus(nodeId: string, position: number) {
    // FocusManager is the single source of truth for focus; the textarea controller
    // syncs the merged content into the DOM through its content effect.
    focusManager.focusNodeAtPosition(nodeId, position, paneId);
  }

  /**
   * Handle creating new nodes when Enter is pressed.
   * Promotes the viewer-local placeholder to a real persisted node (when Enter fires
   * on an empty page's placeholder), deferring store mutations to the next tick —
   * matching contentChanged/nodeTypeChanged/slashCommandSelected — then proceeds to
   * create the actual new sibling node, since that step depends on the promoted node
   * already being present in nodeManager/sharedNodeStore.
   */
  function handleCreateNewNode(detail: CreateNewNodeDetail) {
    const {
      afterNodeId,
      nodeType,
      currentContent,
      newContent,
      originalContent,
      inheritHeaderLevel,
      insertAtBeginning,
      focusOriginalNode,
      newNodeCursorPosition
    } = detail;

    // Validate node creation parameters
    if (!afterNodeId || !nodeType) {
      log.error('Invalid node creation parameters:', { afterNodeId, nodeType });
      return;
    }

    // Everything from here on assumes afterNodeId already exists in nodeManager/
    // sharedNodeStore — true immediately when it's an existing real node, and true
    // only after the placeholder-promotion tick below resolves when it isn't.
    function proceedWithNodeCreation() {
      // Verify the target node exists (should now exist after promotion)
      if (!nodeManager.nodes.has(afterNodeId)) {
        log.error('Target node does not exist:', afterNodeId);
        return;
      }

      // Update current node content if provided and actually changed
      if (currentContent !== undefined) {
        const existingNode = nodeManager.findNode(afterNodeId);
        if (existingNode && existingNode.content !== currentContent) {
          // Use updateNodeContent for node splitting - with new reactive architecture no forcing needed
          nodeManager.updateNodeContent(afterNodeId, currentContent);
        }
      }

      // Create new node using NodeManager - placeholder if empty, real if has content
      let newNodeId: string;

      // CRITICAL FIX: Use afterNode's actual parent from parentsCache
      // The viewer's nodeId represents the viewer's display context (e.g., date node)
      // but the actual parent is stored in sharedNodeStore.getParentsForNode()
      // After indent, the parent relationship is updated in the cache
      const parents = sharedNodeStore.getParentsForNode(afterNodeId);
      const explicitParentId = parents.length > 0 ? parents[0].id : (nodeId ?? null);

      // Header syntax inheritance is handled in createNode().
      const formattedNewContent = newContent || '';

      // IMPORTANT: Enter key ALWAYS creates real persisted nodes (even if blank)
      // Only the first viewer-local placeholder uses the placeholder->promotion cycle
      // All subsequent nodes created via Enter are persisted immediately
      newNodeId = nodeManager.createNode(
        afterNodeId,
        formattedNewContent,
        nodeType,
        inheritHeaderLevel,
        insertAtBeginning || false,
        originalContent,
        !focusOriginalNode, // Focus new node when creating splits, original node when creating above
        paneId,
        false, // isInitialPlaceholder (Enter key never creates initial placeholders)
        explicitParentId // Pass viewer's nodeId as parent (e.g., date node for date viewers)
      );

      // Validate that node creation succeeded
      if (!newNodeId || !nodeManager.nodes.has(newNodeId)) {
        log.error(`Node creation failed for afterNodeId: ${afterNodeId}, newNodeId: ${newNodeId}`);
        return;
      }

      // Set cursor position using FocusManager (single source of truth)
      // For inherited type nodes (Enter key on typed node), use focusNodeFromInheritedType
      // which sets pattern state to 'inherited' (reverts to text only if the plugin's canRevert allows).
      // This is different from pattern-detected type conversions which CAN revert.
      if (newNodeCursorPosition !== undefined && !focusOriginalNode) {
        if (!isA(nodeType, 'text')) {
          // Non-text inherited nodes: Use inherited-type signal (pattern state = 'inherited')
          focusManager.focusNodeFromInheritedType(newNodeId, newNodeCursorPosition, paneId);
        } else {
          // Text nodes: Use regular editing node
          focusManager.focusNodeAtPosition(newNodeId, newNodeCursorPosition, paneId);
        }
      }

      // Handle HTML formatting conversion if needed
      if (newContent && newContent.includes('<span class="markdown-')) {
        setTimeout(() => {
          const markdownContent = htmlToMarkdown(newContent);
          nodeManager.updateNodeContent(newNodeId, markdownContent);
        }, 100);
      }
    }

    // CRITICAL FIX: Handle Enter key on viewer-local placeholder
    // The placeholder is not in nodeManager.nodes until promoted
    // If afterNodeId matches the placeholder, promote it first
    const currentPlaceholderId = placeholderId;
    if (currentPlaceholderId && afterNodeId === currentPlaceholderId && nodeId) {
      log.debug('Promoting placeholder before creating new node:', afterNodeId);

      // Set promotion flag to prevent duplicate placeholder creation
      isPromoting = true;

      // Promote placeholder to real node (blank content is fine)
      const promotedNode = promotePlaceholderToNode(currentPlaceholderId, nodeId, {
        content: currentContent ?? ''
      });
      const promotionParentId = nodeId;

      // Clear placeholder ID synchronously so the next placeholder gets a fresh ID
      resetPlaceholderId();

      // Defer store mutations to next tick: sharedNodeStore.setNode() triggers
      // notifySubscribers(), which calls wildcard subscription callbacks that mutate
      // $state. If called during template render — as happens when Enter is pressed
      // on a brand-new, empty page — Svelte throws "state_unsafe_mutation" and wedges
      // the reactive flush. tick() ensures we're outside render (matches
      // contentChanged/nodeTypeChanged/slashCommandSelected). Node creation continues
      // inside the callback since it depends on the promoted node already being in
      // the store.
      tick().then(() => {
        // Add to shared store and persist immediately (not in-memory only)
        // Persist now so it exists in DB when creating the next node with insertAfterNodeId
        sharedNodeStore.setNode(promotedNode, { type: 'viewer', viewerId }, false);

        // Add to structure tree for immediate visibility
        reactiveStructureTree.addChild({
          parentId: promotionParentId,
          childId: promotedNode.id,
          order: Date.now()
        });

        // Clear promotion flag
        isPromoting = false;

        proceedWithNodeCreation();
      });
      return;
    }

    proceedWithNodeCreation();
  }

  // Handle indenting nodes (Tab key)
  async function handleIndentNode(detail: { nodeId: string }) {
    const { nodeId } = detail;

    try {
      // Validate node exists before indenting
      if (!nodeManager.nodes.has(nodeId)) {
        log.error('Cannot indent non-existent node:', nodeId);
        return;
      }

      // NodeManager.indentNode() persists via updateNode(). The focused textarea
      // is keyed on node id, so it is not remounted and keeps its caret.
      await nodeManager.indentNode(nodeId);
    } catch (error) {
      log.error('Error during node indentation:', error);
    }
  }

  // Handle outdenting nodes (Shift+Tab key)
  async function handleOutdentNode(detail: { nodeId: string }) {
    const { nodeId } = detail;

    try {
      // Validate node exists before outdenting
      if (!nodeManager.nodes.has(nodeId)) {
        log.error('Cannot outdent non-existent node:', nodeId);
        return;
      }

      // NodeManager.outdentNode() persists the outdented node and any transferred
      // siblings via updateNode(). The focused textarea is keyed on node id, so it
      // is not remounted and keeps its caret.
      await nodeManager.outdentNode(nodeId);
    } catch (error) {
      log.error('Error during node outdentation:', error);
    }
  }

  // Handle chevron click to toggle expand/collapse
  function handleToggleExpanded(toggleNodeId: string) {
    nodeManager.toggleExpanded(toggleNodeId);
  }

  /**
   * Navigate to a target node using FocusManager (reactive approach)
   * Passes arrow navigation context to FocusManager for pixel-accurate positioning
   *
   * @param targetNodeId The node to navigate to
   * @param direction Navigation direction ('up' or 'down')
   * @param pixelOffset Horizontal pixel offset to maintain
   */
  function handleNavigateToNode(
    targetNodeId: string,
    direction: 'up' | 'down',
    pixelOffset: number
  ): void {
    // Find the target node
    const targetNode = nodeManager.findNode(targetNodeId);
    if (!targetNode) {
      log.warn(`Target node ${targetNodeId} not found`);
      return;
    }

    // Use FocusManager with arrow navigation context
    // This triggers reactive effects that handle:
    // 1. Switching from view mode to edit mode (isEditing derived value)
    // 2. Focusing the textarea (autoFocus effect in base-node.svelte)
    // 3. Calling controller.enterFromArrowNavigation() with pixel-accurate positioning
    focusManager.focusNodeFromArrowNav(targetNodeId, direction, pixelOffset, paneId);
  }

  // Handle arrow key navigation between nodes using entry/exit methods
  function handleArrowNavigation(detail: NavigateArrowDetail) {
    const { nodeId: eventNodeId, direction, pixelOffset } = detail;

    // Get the visible rows
    const currentVisibleNodes = visibleRows;
    const currentIndex = currentVisibleNodes.findIndex((n) => n.id === eventNodeId);

    if (currentIndex === -1) return;

    // Find next navigable node that accepts navigation
    let targetIndex = direction === 'up' ? currentIndex - 1 : currentIndex + 1;

    while (targetIndex >= 0 && targetIndex < currentVisibleNodes.length) {
      const candidateNode = currentVisibleNodes[targetIndex];

      // Check if this node accepts navigation (skip if it doesn't).
      // Entity rows (no inline node component, rendered read-only via the BaseNode
      // fallback) have nothing to put a caret into — skip them so arrow navigation
      // passes through to the next editable node.
      const candidateType = sharedNodeStore.getNode(candidateNode.id)?.nodeType;
      const acceptsNavigation = candidateType === undefined || !rendersAsEntityRow(candidateType);

      if (acceptsNavigation) {
        // Navigate using reactive approach (FocusManager)
        handleNavigateToNode(candidateNode.id, direction, pixelOffset);
        return;
      }

      // This node doesn't accept navigation - try next one
      targetIndex = direction === 'up' ? targetIndex - 1 : targetIndex + 1;
    }
  }

  // Handle combining current node with previous node (Backspace at start of node)
  // CLEAN DELEGATION: All logic handled by NodeManager
  async function handleCombineWithPrevious(detail: CombineWithPreviousDetail) {
    try {
      const { nodeId: eventNodeId } = detail;

      // Validate node exists before combining
      if (!nodeManager.nodes.has(eventNodeId)) {
        log.error('Cannot combine non-existent node:', eventNodeId);
        return;
      }

      // Protect node types whose data lives outside `.content` (e.g. ai-chat,
      // whose conversation is its message children) from being merged away by
      // a start-of-node Backspace. Guards the current/event node's own type.
      const eventNode = nodeManager.nodes.get(eventNodeId);
      if (eventNode && !pluginRegistry.deletableViaBackspace(eventNode.nodeType)) {
        return;
      }

      const currentVisibleNodes = visibleRows;
      const currentIndex = currentVisibleNodes.findIndex((n) => n.id === eventNodeId);

      if (currentIndex <= 0) {
        return; // No previous node to combine with
      }

      const previousRow = currentVisibleNodes[currentIndex - 1];
      const previousNode = previousRow && sharedNodeStore.getNode(previousRow.id);

      if (!previousNode || !nodeManager.nodes.has(previousNode.id)) {
        log.error('Previous node not found or invalid:', previousRow?.id);
        return;
      }

      // Prevent merging into structured nodes (code-block, quote-block)
      // These nodes have specific formatting that can't accept arbitrary content
      if (!pluginRegistry.acceptsContentMerge(previousNode.nodeType)) {
        return; // Silently prevent merge - user can still delete current node if empty
      }

      // Store the original content length before merge (this is where cursor should be positioned)
      const cursorPositionAfterMerge = previousNode.content.length;

      // Always use combineNodes (handles both empty and non-empty nodes with proper child promotion)
      nodeManager.combineNodes(eventNodeId, previousNode.id, paneId);

      // Always request focus at the merge point (end of original previous node content)
      // Use setTimeout to ensure DOM has updated after the merge operation
      // This ensures:
      // 1. Cursor is positioned at the merge point (not at beginning)
      // 2. Textarea shows the merged content (the controller's content effect syncs it)
      // 3. Consistent behavior for both empty and non-empty node merges
      setTimeout(() => {
        requestNodeFocus(previousNode.id, cursorPositionAfterMerge);
      }, 0);
    } catch (error) {
      log.error('Error during node combination:', error);
    }
  }

  // Handle deleting empty node (Backspace at start of empty node)
  async function handleDeleteNode(detail: DeleteNodeDetail) {
    try {
      const { nodeId: eventNodeId } = detail;

      // Validate node exists before deletion
      if (!nodeManager.nodes.has(eventNodeId)) {
        log.error('Cannot delete non-existent node:', eventNodeId);
        return;
      }

      // Protect node types whose data lives outside `.content` (e.g. ai-chat,
      // whose conversation is its message children) from being deleted away by
      // a start-of-node Backspace. Guards the current/event node's own type.
      const eventNode = nodeManager.nodes.get(eventNodeId);
      if (eventNode && !pluginRegistry.deletableViaBackspace(eventNode.nodeType)) {
        return;
      }

      const currentVisibleNodes = visibleRows;
      const currentIndex = currentVisibleNodes.findIndex((n) => n.id === eventNodeId);

      if (currentIndex <= 0) return; // No previous node to focus

      const previousRow = currentVisibleNodes[currentIndex - 1];
      const previousNode = previousRow && sharedNodeStore.getNode(previousRow.id);

      if (!previousNode || !nodeManager.nodes.has(previousNode.id)) {
        log.error('Previous node not found for focus after deletion:', previousRow?.id);
        // Can't combine without previous node - this shouldn't happen in normal usage
        return;
      }

      // Prevent merging into structured nodes (code-block, quote-block)
      // These nodes have specific formatting that can't accept arbitrary content
      if (!pluginRegistry.acceptsContentMerge(previousNode.nodeType)) {
        // Block the action entirely - don't delete, don't merge, don't focus
        // User must manually delete the node (e.g., Cmd+Backspace) or add content first
        return;
      }

      // Use combineNodes even for empty nodes (handles child promotion properly)
      nodeManager.combineNodes(eventNodeId, previousNode.id, paneId);
      requestNodeFocus(previousNode.id, previousNode.content.length);
    } catch (error) {
      log.error('Error during node deletion:', error);
    }
  }

  // Handle task state changes (checkbox toggles) — route through schema field update
  function handleTaskStateChanged(rowId: string, detail: TaskStateChangedDetail) {
    const { nodeId: eventNodeId, state } = detail;
    const node = sharedNodeStore.getNode(rowId);
    if (!node) return;
    updateSchemaField(
      viewerId,
      eventNodeId,
      'status',
      pluginRegistry.mapStateToSchema(node.nodeType, state, 'status')
    );
  }

  /**
   * Handle node content changes.
   * Promotes the viewer-local placeholder to a real persisted node on first content,
   * deferring store mutations to the next tick (mutating $state during template render
   * throws state_unsafe_mutation). Otherwise routes through nodeManager.
   */
  function handleContentChanged(rowId: string, detail: ContentChangedDetail) {
    const content = detail.content;
    const cursorPosition = detail.cursorPosition ?? content.length;

    // Capture $derived values immediately to prevent race condition
    const currentPlaceholderId = placeholderId;
    const nodeExistsInStore = sharedNodeStore.hasNode(rowId);

    if (
      currentPlaceholderId &&
      rowId === currentPlaceholderId &&
      content.trim() !== '' &&
      nodeId &&
      !nodeExistsInStore &&
      !isPromoting
    ) {
      // ATOMIC PROMOTION: Set flag to block new placeholder creation
      isPromoting = true;

      // Prepare promoted node data synchronously
      const promotedNode = promotePlaceholderToNode(currentPlaceholderId, nodeId, { content });

      // Clear placeholder ID synchronously to prevent re-entry
      resetPlaceholderId();

      // Defer store mutations to next tick
      // sharedNodeStore.setNode() triggers notifySubscribers() which calls wildcard
      // subscription callbacks that mutate $state. If called during template render,
      // Svelte throws "state_unsafe_mutation". tick() ensures we're outside render.
      const promotionParentId = nodeId;
      tick().then(() => {
        // Set editing state BEFORE store update
        focusManager.focusNodeFromTypeConversion(promotedNode.id, cursorPosition, paneId);

        // Add to shared store with persistence enabled
        sharedNodeStore.setNode(promotedNode, { type: 'viewer', viewerId }, false);

        // Add parent-child edge to reactiveStructureTree
        reactiveStructureTree.addChild({
          parentId: promotionParentId,
          childId: promotedNode.id,
          order: Date.now()
        });

        // Clear promotion flag after state updates complete
        isPromoting = false;
      });
    } else {
      // Regular node content update (placeholder flag is handled automatically)
      nodeManager.updateNodeContent(rowId, content);
    }
  }

  /**
   * Whether the structural rules allow `node` to become a `newNodeType`: under its parent and
   * over its children for a stored node, under the viewed node for the placeholder. The
   * database refuses a type change that breaks them, so the node is left as it is instead.
   */
  function typeChangeAllowed(rowId: string, newNodeType: string): boolean {
    let allowed: boolean;
    if (sharedNodeStore.hasNode(rowId)) {
      allowed = nodeManager.canTakeType(rowId, newNodeType);
    } else {
      const viewed = nodeId ? sharedNodeStore.getNode(nodeId) : undefined;
      allowed = !viewed || canHaveChild(viewed.nodeType, newNodeType);
    }
    if (!allowed) {
      log.debug('Type change refused by the structural rules:', {
        nodeId: rowId,
        newType: newNodeType
      });
    }
    return allowed;
  }

  /**
   * Handle node type changes (pattern-detected conversions).
   * When the target is the viewer-local placeholder, promotes it to a real node of the
   * new type using the same tick-deferred, isPromoting-guarded path as contentChanged /
   * slashCommandSelected. Otherwise updates the existing node's content + type.
   */
  async function handleNodeTypeChanged(rowId: string, detail: NodeTypeChangedDetail) {
    const newNodeType = detail.nodeType;
    let cleanedContent = detail.cleanedContent;
    // Use cursor position from event (captured by TextareaController)
    const cursorPosition = detail.cursorPosition ?? 0;

    if (!typeChangeAllowed(rowId, newNodeType)) return;

    // Load component BEFORE updating node type (only if plugin has one)
    if (!nodeLoader.has(newNodeType) && pluginRegistry.hasNodeComponent(newNodeType)) {
      await nodeLoader.load(newNodeType);
    }

    // Normalize content for code-block conversion
    if (isA(newNodeType, 'code-block')) {
      cleanedContent = normalizeCodeBlockContent(cleanedContent);
    }

    // Handle placeholder nodes - promote them to real nodes with the new type
    const currentPlaceholderId = placeholderId;
    const nodeExistsInStore = sharedNodeStore.hasNode(rowId);
    if (
      nodeId &&
      currentPlaceholderId &&
      rowId === currentPlaceholderId &&
      !nodeExistsInStore &&
      !isPromoting
    ) {
      // ATOMIC PROMOTION: Set flag to block new placeholder creation
      isPromoting = true;

      // Promote placeholder to real node with the new type
      const promotedNode = promotePlaceholderToNode(currentPlaceholderId, nodeId, {
        content: cleanedContent ?? '',
        nodeType: newNodeType
      });

      // Clear placeholder ID synchronously to prevent re-entry
      resetPlaceholderId();

      // Defer store mutations to next tick to avoid
      // state_unsafe_mutation during template render (matches contentChanged path).
      const promotionParentId = nodeId;
      tick().then(() => {
        // Set editing state so the promoted component sees focus on mount (deferred:
        // a synchronous focus write runs during the render flush and also throws).
        focusManager.focusNodeFromTypeConversion(promotedNode.id, cursorPosition, paneId);

        // Add to store and trigger persistence
        sharedNodeStore.setNode(promotedNode, { type: 'viewer', viewerId }, false);

        // CRITICAL: Add parent-child edge to reactiveStructureTree immediately
        // This makes the promoted node visible in visibleRows, which causes
        // shouldShowPlaceholder to become false, switching from placeholder to real child.
        reactiveStructureTree.addChild({
          parentId: promotionParentId,
          childId: promotedNode.id,
          order: Date.now()
        });

        // Clear promotion flag after state updates complete
        isPromoting = false;
      });
    } else {
      // Defer the focus + content/type writes to next tick: run synchronously they
      // mutate $state during the keystroke's render flush and throw state_unsafe_mutation.
      // No explicit hasNode guard needed here (unlike the slash handler): these route
      // through nodeManager.updateNodeContent/updateNodeType, which internally
      // `if (!node) return` when node.id was promoted/removed since the event fired.
      tick().then(() => {
        focusManager.focusNodeFromTypeConversion(rowId, cursorPosition, paneId);

        // Update content if cleanedContent is provided (e.g., from contentTemplate)
        if (cleanedContent !== undefined) {
          nodeManager.updateNodeContent(rowId, cleanedContent);
        }

        // Update node type through proper API (triggers component re-render)
        nodeManager.updateNodeType(rowId, newNodeType);
      });
    }
  }

  /**
   * Handle slash command selection.
   * Placeholder promotion uses the tick-deferred, isPromoting-guarded path; existing
   * nodes get contentTemplate + nodeType applied atomically in one store update.
   */
  async function handleSlashCommandSelected(rowId: string, detail: SlashCommandSelectedDetail) {
    // Use cursor position from event (captured by TextareaController)
    const cursorPosition = detail.cursorPosition ?? 0;
    const newNodeType = detail.nodeType;

    if (!typeChangeAllowed(rowId, newNodeType)) return;

    // Load component BEFORE updating node type (only if plugin has one)
    if (!nodeLoader.has(newNodeType) && pluginRegistry.hasNodeComponent(newNodeType)) {
      await nodeLoader.load(newNodeType);
    }

    log.debug('slashCommandSelected:', {
      nodeId: rowId,
      newType: detail.nodeType,
      hasViewerPlaceholder: !!placeholderId
    });

    // CRITICAL FIX: Treat slash commands on placeholders as real node type changes
    // They must persist to database, not just update locally
    // Use same batching logic as real nodes to ensure atomic persistence
    // Also check if node doesn't already exist in store (prevents duplicate promotion)
    const cmdDef = pluginRegistry.findSlashCommand(detail.command);
    const currentPlaceholderId = placeholderId;
    const nodeExistsInStore = sharedNodeStore.hasNode(rowId);
    if (
      nodeId &&
      currentPlaceholderId &&
      rowId === currentPlaceholderId &&
      !nodeExistsInStore &&
      !isPromoting
    ) {
      // ATOMIC PROMOTION: Set flag to block new placeholder creation
      isPromoting = true;

      log.debug('Promoting placeholder to real node with type:', detail.nodeType);
      // Promote placeholder to real node with the new type
      const promotedNode = promotePlaceholderToNode(currentPlaceholderId, nodeId, {
        nodeType: detail.nodeType
      });

      // Clear placeholder ID synchronously to prevent re-entry
      resetPlaceholderId();

      // Defer store mutations to next tick
      // sharedNodeStore.setNode() triggers notifySubscribers() which calls wildcard
      // subscription callbacks that mutate $state. If called during template render,
      // Svelte throws "state_unsafe_mutation". tick() ensures we're outside render.
      const promotionParentId = nodeId;
      tick().then(() => {
        // Set editing state so the promoted component sees focus on mount.
        // Deferred with the store writes — a synchronous focus write here runs during
        // the keystroke's render flush and also throws state_unsafe_mutation.
        focusManager.focusNodeFromTypeConversion(promotedNode.id, cursorPosition, paneId);

        // Add to store and trigger persistence
        // Note: domain events handles parent-child relationship via edge:created events
        sharedNodeStore.setNode(promotedNode, { type: 'viewer', viewerId }, false);

        // CRITICAL: Add parent-child edge to reactiveStructureTree immediately
        // This makes the promoted node visible in visibleRows, which causes
        // shouldShowPlaceholder to become false, switching the binding from placeholder to real child.
        // Backend will also create the edge when persisting, and the daemon event will confirm (no-op since already added).
        reactiveStructureTree.addChild({
          parentId: promotionParentId,
          childId: promotedNode.id,
          order: Date.now()
        });

        // Clear promotion flag after state updates complete
        isPromoting = false;
      });
    } else {
      log.debug('Updating node type for real node');
      // Apply contentTemplate + nodeType atomically via a single store update.
      // Two separate updates would race (the second cancels the first's persist).
      const contentTemplate = cmdDef?.contentTemplate;
      const updatePayload: Record<string, unknown> = { nodeType: detail.nodeType };
      if (contentTemplate !== undefined) {
        updatePayload.content = contentTemplate;
      }
      // Defer the focus + store writes to next tick: run synchronously they mutate
      // $state during the keystroke's render flush and throw state_unsafe_mutation.
      // Guard the whole operation with hasNode — if node.id was promoted/removed since
      // the event fired, there is nothing left to convert: skip focus, the update
      // (which would log "Cannot update non-existent node"), and the custom-entity flow.
      tick().then(() => {
        if (!sharedNodeStore.hasNode(rowId)) return;
        focusManager.focusNodeFromTypeConversion(rowId, cursorPosition, paneId);
        sharedNodeStore.updateNode(rowId, updatePayload, { type: 'viewer', viewerId });
      });
    }
  }

  // The Comments panel: open or closed, the node it is open on, and the total shown on
  // the header's count (none while unread or unavailable: never shown as zero).
  const commentsPanel = $derived(
    commentsRootId ? commentsStore.panel(paneId, commentsRootId) : undefined
  );
  const commentsTotal = $derived.by(() => {
    const state = commentsRootId ? commentsStore.get(commentsRootId) : undefined;
    return state?.status === 'ready' ? countThreads(state.threads) : null;
  });

  /** The open node's row and its descendants' rows, which the bracket holds. */
  const bracketRowIds = $derived.by<string[]>(() => {
    const target = commentsPanel?.targetId;
    if (!target || target === commentsRootId) return [];
    const start = rowsToRender.findIndex((row) => row.id === target);
    if (start < 0) return [];
    const ids = [target];
    for (let i = start + 1; i < rowsToRender.length; i++) {
      if (rowsToRender[i].depth <= rowsToRender[start].depth) break;
      ids.push(rowsToRender[i].id);
    }
    return ids;
  });

  // The rows to render: the visible rows, or the one placeholder row of an empty page
  const rowsToRender = $derived.by<OutlineRow[]>(() => {
    if (visibleRows.length > 0) return visibleRows;
    return placeholderId ? [{ id: placeholderId, depth: 0 }] : [];
  });

  // CLEAN REACTIVE PATTERN: Compute placeholder state instead of coordinating it
  // Pure $derived - no manual effects or state coordination needed
  const shouldShowPlaceholder = $derived.by(() => {
    if (!nodeId) return false;
    if (isPromoting) return false; // Block during promotion to prevent race
    // A child could not be saved under a parent the backend does not have yet.
    if (sharedNodeStore.isUnsavedPlaceholder(nodeId)) return false;
    return visibleRows.length === 0;
  });

  // Scroll position management now consolidated into main onMount above
  // This eliminates redundant onMount callbacks while preserving all functionality
  // The cleanup function returned from onMount handles scroll listener removal on unmount

  // Component loading: All components loaded dynamically via plugin registry
  // Loading is triggered in loadChildrenForParent when node data arrives (event-driven, no effects)
  // Components are cached in nodeLoader for subsequent renders

  // Clean up on component unmount and flush pending saves
  onDestroy(() => {
    // Unregister this viewer from the expansion coordinator
    NodeExpansionCoordinator.unregisterViewer(tabId);

    // CRITICAL: Commit ALL active batches globally BEFORE flushing
    // This ensures node type conversions (which use batches) are saved
    // We must commit globally because visible nodes might be empty if viewer already unmounted
    sharedNodeStore.commitAllBatches();

    // Note: PersistenceCoordinator removed
    // SimplePersistenceCoordinator handles debouncing inline in shared-node-store

    // Set cancellation flag to prevent stale writes
    isDestroyed = true;
  });
</script>

<!-- Base Node Viewer: Header + Scrollable Children Area -->
{#snippet commentsCount()}
  {#if commentsRootId && commentsTotal !== null}
    <CommentCountButton
      size="header"
      count={commentsTotal}
      active={commentsPanel !== undefined}
      onclick={() => commentsStore.togglePanel(paneId, commentsRootId)}
    />
  {/if}
{/snippet}

<div class="base-node-viewer" bind:this={viewerElement}>
<div class="viewer-main">
  <!-- Header Section - Default editable header or custom snippet -->
  {#if header}
    <!-- Custom header provided via snippet (e.g., DateNodeViewer's date navigation) -->
    <div class="viewer-header">
      <div class="viewer-header-content">{@render header()}</div>
      {@render commentsCount()}
    </div>
  {:else}
    <!-- Default editable header (no custom snippet provided) -->
    <div class="viewer-editable-header">
      <HeaderInput
        id="viewer-header-{paneId}-{nodeId ?? 'default'}"
        value={isHeaderBeingEdited ? currentViewedNode?.content || '' : headerDisplayValue}
        oninput={(value) => !schemaFormLoader.hasTitleTemplate && handleHeaderInput(value)}
        onfocus={() => {
          if (schemaFormLoader.hasTitleTemplate) return;
          isHeaderBeingEdited = true;
          beginHeaderEdit();
        }}
        onblur={() => {
          isHeaderBeingEdited = false;
          endHeaderEdit();
        }}
        readonly={schemaFormLoader.hasTitleTemplate}
        placeholder={schemaFormLoader.hasTitleTemplate
          ? (schemaFormLoader.genericSchema?.titleTemplate ?? 'Untitled')
          : 'Untitled'}
        ariaLabel="Page title"
      />
      {@render commentsCount()}
    </div>
  {/if}

  <!-- Schema-Driven Properties Panel - fixed between header and content area -->
  <!-- Type-specific schema forms use plugin registry for smart dispatch -->
  <!-- Types with a hardcoded form (task, person) use it; everything else falls back to the
       generic GenericSchemaForm — including core types with no registered form (project) -->
  <!-- Only render when a schema form is known to exist: null means "checked, none registered" -->
  {#if currentViewedNode && nodeId && schemaFormLoader.getForm(currentViewedNode.nodeType)}
    {@const TypedSchemaForm = schemaFormLoader.getForm(
      currentViewedNode.nodeType
    ) as SchemaFormComponent}
    <div class="schema-form-container">
      <TypedSchemaForm {nodeId} />
    </div>
  {:else if currentViewedNode && nodeId && schemaFormLoader.genericSchema}
    <!-- Generic schema-driven form. No extra type check is needed: genericSchema is only
         populated by the loader's no-hardcoded-form path, and only when the backend
         actually returned a schema — so a type with no schema renders nothing here. -->
    <!-- autoOpen is captured once at GenericSchemaForm mount time (not reactively synced).
         Safe only because this branch doesn't render until genericSchema is loaded, so
         hasTitleTemplate is already final by the time autoOpen is read. -->
    <div class="schema-form-container">
      <GenericSchemaForm
        {nodeId}
        schema={schemaFormLoader.genericSchema}
        autoOpen={schemaFormLoader.hasTitleTemplate || sharedNodeStore.isUnsavedPlaceholder(nodeId)}
      />
    </div>
  {/if}

  <!-- Scrollable Node Content Area (children structure) -->
  <div class="node-content-area" bind:this={scrollContainer}>
    {#each rowsToRender as row (row.id)}
      <div class="node-container" style="margin-left: {row.depth * 2.5}rem">
        <NodeRow
          id={row.id}
          components={nodeLoader}
          {paneId}
          onCreateNewNode={handleCreateNewNode}
          onIndentNode={handleIndentNode}
          onOutdentNode={handleOutdentNode}
          onNavigateArrow={handleArrowNavigation}
          onContentChanged={handleContentChanged}
          onNodeTypeChanged={handleNodeTypeChanged}
          onSlashCommandSelected={handleSlashCommandSelected}
          onTaskStateChanged={handleTaskStateChanged}
          onCombineWithPrevious={handleCombineWithPrevious}
          onDeleteNode={handleDeleteNode}
          onToggleExpanded={handleToggleExpanded}
        />
      </div>
    {/each}
  </div>

  <!-- Backlinks Panel - outside scroll area, fixed at bottom of viewer -->
  {#if nodeId}
    <BacklinksPanel backlinks={currentViewedNode?.mentionedIn ?? []} />
  {/if}
</div>

  {#if commentsRootId && commentsPanel}
    <CommentsPanel
      rootId={commentsRootId}
      {paneId}
      targetId={commentsPanel.targetId}
      activeCommentId={commentsPanel.activeCommentId}
      selection={commentsPanel.selection}
    />
    {#if viewerElement && scrollContainer}
      <CommentsConnector
        host={viewerElement}
        nodeArea={scrollContainer}
        rowIds={bracketRowIds}
        targetId={commentsPanel.targetId}
        align={commentsPanel.align}
      />
    {/if}
  {/if}
</div>

<!-- Template structure fixed -->

<style>
  /* Base container - full height layout: the viewer, and the Comments panel at its right */
  .base-node-viewer {
    position: relative;
    display: flex;
    height: 100%;
    width: 100%;
  }

  .viewer-main {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
  }

  /* Default editable header section - borderless design */
  .viewer-editable-header {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    flex-shrink: 0;
    padding: 1rem;
    border-bottom: 1px solid hsl(var(--border));
    background: hsl(var(--background));
  }

  /* Custom header section - fixed at top, doesn't scroll */
  .viewer-header {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    flex-shrink: 0;
    padding: 1rem;
    border-bottom: 1px solid hsl(var(--border));
    background: hsl(var(--background));
  }

  /* Schema form container - between header and content. Takes the form's own
     height up to a cap, and gives height back before the children area drops
     below its minimum; the form scrolls its fields inside whatever it gets. */
  .schema-form-container {
    display: flex;
    flex-direction: column;
    flex: 0 1 auto;
    min-height: 0;
    max-height: var(--viewer-form-max-height);
    padding: 0 var(--viewer-padding-horizontal);
    background: hsl(var(--background));
  }

  /* However short the viewer, a form keeps its header row: only its fields give up height */
  .schema-form-container:has(:global(.schema-form-header)) {
    min-height: var(--viewer-form-header-height);
  }

  /* Default header content styling - large, prominent titles */
  .viewer-header :global(h1) {
    font-size: 2rem;
    font-weight: 500;
    color: hsl(var(--muted-foreground));
    margin: 0;
  }

  .viewer-editable-header > :global(:first-child) {
    flex: 1;
    min-width: 0;
  }

  .viewer-header-content {
    flex: 1;
    min-width: 0;
  }

  /* Scrollable node content area for children structure. Positioned, so the comments
     bracket drawn inside it scrolls with the rows. */
  .node-content-area {
    position: relative;
    flex: 1;
    overflow-y: auto;
    overflow-x: hidden;
    /* A floor, so an expanded form never squeezes the children out of view */
    min-height: var(--viewer-children-min-height);
    padding: var(--viewer-padding-vertical) var(--viewer-padding-horizontal);
    padding-bottom: var(
      --viewer-padding-bottom
    ); /* Reduced padding - backlinks panel is now sticky within this container */
    display: flex;
    flex-direction: column;
    gap: 0; /* 0px gap - all spacing from node padding for 8px total */

    /* Autohide scrollbar - only show when scrolling */
    scrollbar-width: thin; /* Firefox */
    scrollbar-color: transparent transparent; /* Firefox - hidden by default */
  }

  /* Show scrollbar on hover or while scrolling */
  .node-content-area:hover,
  .node-content-area:active {
    scrollbar-color: hsl(var(--muted-foreground) / 0.3) transparent; /* Firefox */
  }

  /* WebKit (Chrome, Safari, Edge) scrollbar styling */
  .node-content-area::-webkit-scrollbar {
    width: 8px;
  }

  .node-content-area::-webkit-scrollbar-track {
    background: transparent;
  }

  .node-content-area::-webkit-scrollbar-thumb {
    background: transparent;
    border-radius: 4px;
  }

  /* Show scrollbar on hover or while scrolling */
  .node-content-area:hover::-webkit-scrollbar-thumb,
  .node-content-area:active::-webkit-scrollbar-thumb {
    background: hsl(var(--muted-foreground) / 0.3);
  }

  .node-content-area::-webkit-scrollbar-thumb:hover {
    background: hsl(var(--muted-foreground) / 0.5);
  }

  .base-node-viewer {
    /* Default font values for positioning calculations */
    --font-size: 1rem;
    --line-height: 1.6;
    /* Note: --circle-offset/--circle-diameter/--circle-text-gap and
       --icon-vertical-position are defined globally in app.css */
  }

  .node-container {
    /* Individual node wrapper - no additional spacing */
    /* Allow chevrons to extend outside container bounds */
    overflow: visible;
  }

  /* Reset ordered list counter at viewer level */
  .base-node-viewer {
    counter-reset: ordered-list-counter;
  }

  /* Also reset when ordered list sequence is broken by non-list nodes */
  /* Using data attribute for semantic clarity and maintainability */
  .base-node-viewer > *:not([data-node-type='ordered-list']) {
    counter-reset: ordered-list-counter;
  }
</style>
