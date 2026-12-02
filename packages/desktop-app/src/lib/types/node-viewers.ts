/**
 * Type definitions for the node viewer plugin system
 */

import type { Component, Snippet } from 'svelte';
import type { NodeCallbackProps } from '$lib/design/components/node-row-types';

/**
 * Unified interface for page-level node viewers
 * Used by: DateNodeViewer, BaseNodeViewer, and future custom viewers
 *
 * Viewers are decoupled from the tab system - they report navigation via callbacks
 * and the parent component decides what to do with it. There is deliberately no
 * onTitleChange/title-push callback: tab titles are always derived from tab content
 * (see computeTabTitle in tab-title.ts), never pushed by a viewer as a side effect of
 * rendering — pushing a computed title during mount/render is what caused a
 * state_unsafe_mutation bug.
 */
export interface NodeViewerProps {
  nodeId: string; // The node to display (date string "2025-10-20", UUID, etc.)
  onNodeIdChange?: (nodeId: string) => void; // Callback when viewer navigates to different node
  header?: Snippet; // Optional custom header snippet
}

/**
 * Props interface for individual node components (TaskNode, TextNode, etc.)
 * These wrap BaseNode and are used WITHIN BaseNodeViewer.
 *
 * A node component is given its node's id and reads the node from the store by id;
 * it is never handed a copy of the node's data. What the user does to it goes out
 * through the callback props.
 */
export interface NodeComponentProps extends NodeCallbackProps {
  nodeId: string;
  autoFocus?: boolean;
}

export type NodeViewerComponent = Component<NodeViewerProps>;

export interface ViewerRegistration {
  component?: NodeViewerComponent;
  lazyLoad?: () => Promise<{ default: NodeViewerComponent }>;
  priority: number; // Higher priority overrides default viewers
}

export interface BaseNodeViewer {
  // Required props
  nodeId: string;
  content: string;
  nodeType: string;

  // Optional props
  autoFocus?: boolean;
  inheritHeaderLevel?: number;
  children?: string[];
}
