/**
 * The focus manager owns the edit session: the one node being edited, in one pane, with
 * its draft and its selection ([An explicit edit session owns a focused node's draft and
 * caret](nodespace://502f49b8-b2ec-43a5-b939-86051b5ba5bc)).
 *
 * While a session is open its textarea is uncontrolled: every input writes the draft and
 * the selection here, and nothing pushes store content into the element. A database
 * change to the node reaches the element only through `acceptRemoteContent`, and only
 * while the draft still equals the base the session opened with; otherwise the store
 * keeps the draft and raises its conflict notification.
 *
 * A caret request (`CursorPosition`) is part of the session. The textarea that shows the
 * session applies it once, when it mounts or, for a textarea already mounted, when the
 * request is made, and turns it into the session's selection. A textarea that mounts
 * later for the same session (a remount when the row's component changes) restores that
 * selection. Only the surface attached to the session can close it: when the person
 * leaves the textarea, or when the textarea is removed and no other textarea took the
 * session over in the same DOM update.
 *
 * Components derive their editing state from `editingNodeId` and `editingPaneId`.
 */

import { onRemoteNodeApplied } from './remote-node-events';

/** Where the caret goes when a session opens or is retargeted. */
export type CursorPosition =
  | { type: 'default'; skipSyntax?: boolean }
  | { type: 'absolute'; position: number }
  | { type: 'arrow-navigation'; direction: 'up' | 'down'; pixelOffset: number }
  | { type: 'line-column'; line: number; skipSyntax?: boolean }
  /** A type conversion: the node becomes the converted type with the caret kept. */
  | { type: 'node-type-conversion'; position: number }
  /** A node created by Enter that inherits its parent's type. */
  | { type: 'inherited-type'; position: number };

export interface EditSelection {
  start: number;
  end: number;
  direction: 'forward' | 'backward' | 'none';
}

/** The element that shows a session: the textarea controller of the edited row. */
export interface EditSurface {
  /** Apply the session's caret request, or its selection, to the element and focus it. */
  applySessionPlacement(): void;
  /** Write the session's draft into the element (a remote change was accepted). */
  showDraft(): void;
}

export class EditSession {
  readonly nodeId: string;
  readonly paneId: string;
  /** The store content when the draft was taken, advanced when a remote change is accepted. */
  base = $state<string | null>(null);
  /** The text being edited; null until a textarea shows the session. */
  draft = $state<string | null>(null);
  selection = $state<EditSelection | null>(null);
  /** A caret request not applied yet. */
  caret = $state<CursorPosition | null>(null);
  /** The textarea showing the session, or null between a remount's removal and mount. */
  surface: EditSurface | null = null;

  constructor(nodeId: string, paneId: string, caret: CursorPosition | null) {
    this.nodeId = nodeId;
    this.paneId = paneId;
    this.caret = caret;
  }

  is(nodeId: string, paneId: string): boolean {
    return this.nodeId === nodeId && this.paneId === paneId;
  }

  /**
   * Whether the session has been edited since its base was taken. The base is the
   * content the session opened with, advanced only when a remote change is accepted,
   * so a draft that has been saved still counts: a remote change to a node edited in
   * this session is held as a conflict until the session closes.
   */
  get hasUnsavedDraft(): boolean {
    return this.draft !== null && this.draft !== this.base;
  }
}

let _session = $state<EditSession | null>(null);

/**
 * Open a session on (nodeId, paneId) with a caret request, or retarget the open one.
 * A retarget of a mounted, attached textarea is applied to it at once.
 */
function openSession(nodeId: string, paneId: string, caret: CursorPosition): void {
  const current = _session;
  if (current && current.is(nodeId, paneId)) {
    current.caret = caret;
    current.surface?.applySessionPlacement();
    return;
  }
  _session = new EditSession(nodeId, paneId, caret);
}

export const focusManager = {
  /** The open edit session, if any. */
  get session(): EditSession | null {
    return _session;
  },

  get editingNodeId(): string | null {
    return _session?.nodeId ?? null;
  },

  get editingPaneId(): string | null {
    return _session?.paneId ?? null;
  },

  /** The session's caret request not yet applied. */
  get cursorPosition(): CursorPosition | null {
    return _session?.caret ?? null;
  },

  /** The session on (nodeId, paneId), if that is the open one. */
  sessionFor(nodeId: string, paneId: string): EditSession | null {
    return _session && _session.is(nodeId, paneId) ? _session : null;
  },

  /** Focus a node at the beginning of its first line, after any syntax. */
  focusNode(nodeId: string, paneId: string): void {
    openSession(nodeId, paneId, { type: 'default', skipSyntax: true });
  },

  /** Open a session on a node unless that node is already in session in that pane. */
  ensureSession(nodeId: string, paneId: string): void {
    if (!_session || !_session.is(nodeId, paneId)) {
      openSession(nodeId, paneId, { type: 'default', skipSyntax: true });
    }
  },

  focusNodeAtPosition(nodeId: string, position: number, paneId: string): void {
    openSession(nodeId, paneId, { type: 'absolute', position });
  },

  focusNodeAtLine(nodeId: string, paneId: string, line?: number, skipSyntax?: boolean): void {
    openSession(nodeId, paneId, {
      type: 'line-column',
      line: line ?? 0,
      skipSyntax: skipSyntax ?? true
    });
  },

  /** Focus a node from arrow navigation, keeping the caret's horizontal pixel offset. */
  focusNodeFromArrowNav(
    nodeId: string,
    direction: 'up' | 'down',
    pixelOffset: number,
    paneId: string
  ): void {
    openSession(nodeId, paneId, { type: 'arrow-navigation', direction, pixelOffset });
  },

  /**
   * Keep a node in session across a type conversion, with the caret at `position`.
   *
   * When the conversion replaces the row's component (`surfaceReplaced`, the node type
   * changes), the old textarea is detached before it is removed, so its blur does not
   * close the session, and the draft is dropped so the textarea that mounts takes the
   * converted content from the store. Otherwise the mounted textarea is retargeted.
   */
  focusNodeFromTypeConversion(
    nodeId: string,
    position: number,
    paneId: string,
    surfaceReplaced: boolean
  ): void {
    const caret: CursorPosition = { type: 'node-type-conversion', position };
    const current = _session;
    if (surfaceReplaced && current && current.is(nodeId, paneId)) {
      current.surface = null;
      current.draft = null;
      current.base = null;
      current.selection = null;
      current.caret = caret;
      return;
    }
    openSession(nodeId, paneId, caret);
  },

  /** Focus a node that Enter created with its parent's type, the caret at `position`. */
  focusNodeFromInheritedType(nodeId: string, position: number, paneId: string): void {
    openSession(nodeId, paneId, { type: 'inherited-type', position });
  },

  /**
   * Attach the textarea that shows (nodeId, paneId) to its session, taking the store's
   * `content` as base and draft when the session has no draft yet. Returns the session,
   * or null when (nodeId, paneId) is not in session.
   */
  attachSurface(
    nodeId: string,
    paneId: string,
    surface: EditSurface,
    content: string
  ): EditSession | null {
    const session = _session;
    if (!session || !session.is(nodeId, paneId)) return null;
    session.surface = surface;
    if (session.draft === null) {
      session.base = content;
      session.draft = content;
    }
    return session;
  },

  /** Record what the attached textarea holds after an input or a caret move. */
  recordEdit(surface: EditSurface, draft: string, selection: EditSelection): void {
    const session = _session;
    if (!session || session.surface !== surface) return;
    session.draft = draft;
    session.selection = selection;
  },

  /** Record the selection the attached textarea holds after a caret move. */
  recordSelection(surface: EditSurface, selection: EditSelection): void {
    const session = _session;
    if (!session || session.surface !== surface) return;
    session.selection = selection;
  },

  /** Close the session if `surface` is still the textarea attached to it. */
  closeFromSurface(surface: EditSurface): void {
    if (_session && _session.surface === surface) {
      _session = null;
    }
  },

  /** Whether `nodeId` is in session with a draft that differs from its base. */
  hasUnsavedDraft(nodeId: string): boolean {
    return _session?.nodeId === nodeId && _session.hasUnsavedDraft;
  },

  /**
   * A database change to `nodeId` was applied to the store. A session on the node
   * whose draft equals its base takes it: base and draft become `content` in one step,
   * the selection is clamped, and the attached textarea shows it.
   */
  acceptRemoteContent(nodeId: string, content: string): void {
    const session = _session;
    if (!session || session.nodeId !== nodeId || session.draft === null) return;
    if (session.hasUnsavedDraft || session.draft === content) return;
    session.base = content;
    session.draft = content;
    if (session.selection) {
      session.selection = {
        start: Math.min(session.selection.start, content.length),
        end: Math.min(session.selection.end, content.length),
        direction: session.selection.direction
      };
    }
    session.surface?.showDraft();
  },

  /** Close the session (no node is being edited). */
  clearEditing(): void {
    _session = null;
  },

  isNodeEditing(nodeId: string): boolean {
    return _session?.nodeId === nodeId;
  }
};

// A node the daemon sent reaches the edit session here, not through the store: the store
// takes it into confirmed state without knowing who is editing.
onRemoteNodeApplied((node) => focusManager.acceptRemoteContent(node.id, node.content));
