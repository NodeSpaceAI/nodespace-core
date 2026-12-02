/**
 * Shared types for the viewer's per-row rendering (NodeRow) surface.
 *
 * A node component (BaseNode and the `*Node` wrappers around it) reports what the
 * user did through typed callback props, declared once here as NodeCallbackProps.
 * NodeRow binds them to the viewer's handlers.
 */

export interface CreateNewNodeDetail {
  afterNodeId: string;
  nodeType: string;
  currentContent?: string;
  newContent?: string;
  originalContent?: string;
  inheritHeaderLevel?: number;
  cursorAtBeginning?: boolean;
  insertAtBeginning?: boolean;
  focusOriginalNode?: boolean;
  newNodeCursorPosition?: number;
}

export interface NavigateArrowDetail {
  nodeId: string;
  direction: 'up' | 'down';
  pixelOffset: number;
}

export interface ContentChangedDetail {
  content: string;
  cursorPosition?: number;
}

export interface NodeTypeChangedDetail {
  nodeType: string;
  cleanedContent?: string;
  cursorPosition?: number;
}

export interface SlashCommandSelectedDetail {
  command: string;
  nodeType: string;
  cursorPosition?: number;
}

export interface IconClickDetail {
  nodeId: string;
  nodeType: string;
  currentState?: string;
}

export interface TaskStateChangedDetail {
  nodeId: string;
  state: string;
}

export interface NodeIdDetail {
  nodeId: string;
}

export interface CombineWithPreviousDetail {
  nodeId: string;
  currentContent: string;
}

export interface DeleteNodeDetail {
  nodeId: string;
}

/**
 * Callback props every node component accepts. Each is optional on the component
 * (a node mounted on its own reports nowhere); NodeRow supplies all of them.
 */
export interface NodeCallbackProps {
  onCreateNewNode?: (_detail: CreateNewNodeDetail) => void;
  onIndentNode?: (_detail: NodeIdDetail) => void;
  onOutdentNode?: (_detail: NodeIdDetail) => void;
  onNavigateArrow?: (_detail: NavigateArrowDetail) => void;
  onContentChanged?: (_detail: ContentChangedDetail) => void;
  onNodeTypeChanged?: (_detail: NodeTypeChangedDetail) => void;
  onSlashCommandSelected?: (_detail: SlashCommandSelectedDetail) => void;
  onIconClick?: (_detail: IconClickDetail) => void;
  onTaskStateChanged?: (_detail: TaskStateChangedDetail) => void;
  onCombineWithPrevious?: (_detail: CombineWithPreviousDetail) => void;
  onDeleteNode?: (_detail: DeleteNodeDetail) => void;
}

/** Callback props NodeRow forwards node callbacks to, each told which node it came from. */
export interface NodeRowCallbacks {
  onCreateNewNode: (_detail: CreateNewNodeDetail) => void;
  onIndentNode: (_detail: NodeIdDetail) => void;
  onOutdentNode: (_detail: NodeIdDetail) => void;
  onNavigateArrow: (_detail: NavigateArrowDetail) => void;
  onContentChanged: (_nodeId: string, _detail: ContentChangedDetail) => void;
  onNodeTypeChanged: (_nodeId: string, _detail: NodeTypeChangedDetail) => void;
  onSlashCommandSelected: (_nodeId: string, _detail: SlashCommandSelectedDetail) => void;
  onTaskStateChanged: (_nodeId: string, _detail: TaskStateChangedDetail) => void;
  onCombineWithPrevious: (_detail: CombineWithPreviousDetail) => void;
  onDeleteNode: (_detail: DeleteNodeDetail) => void;
  onToggleExpanded: (_nodeId: string) => void;
}
