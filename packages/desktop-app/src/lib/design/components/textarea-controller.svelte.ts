/**
 * TextareaController (Svelte 5 Reactive Version)
 *
 * Architecture: Hybrid imperative/reactive design
 * - TextareaController CLASS: Pure TypeScript, works in tests without Svelte context
 * - createTextareaController FACTORY: Wraps class with reactive effects for components
 *
 * Key Design Decisions:
 * - Dual usage: Class can be instantiated directly in tests, or via factory in components
 * - Content sync effect: KEPT - necessary for external content changes (daemon events, undo/redo)
 * - Config sync effect: ELIMINATED - controller stores getter, reads on-demand
 * - Early-returns in updateContent() prevent unnecessary DOM operations
 *
 * Effect Elimination Strategy:
 * - Config: Controller stores getConfig getter, reads via this.config getter
 *   Tests pass simple functions: () => ({ allowMultiline: true })
 * - Content: Effect kept because external changes need to sync to textarea DOM
 *   The early-return (if textarea.value === content) makes it efficient
 *
 * Migration Pattern (from original class-based controller):
 * - Element passed via callback for fine-grained reactivity
 * - Config passed as getter (no effect needed)
 * - Content synced via effect (external changes)
 * - Internal state uses $state for Svelte 5 reactivity
 */

import { isA } from '$lib/types/core-node-types';
import type { SlashCommandContext } from '$lib/services/slash-command-service';
import { KeyboardCommandRegistry } from '$lib/services/keyboard-command-registry';
import { CreateNodeCommand } from '$lib/commands/keyboard/create-node.command';
import { IndentNodeCommand } from '$lib/commands/keyboard/indent-node.command';
import { OutdentNodeCommand } from '$lib/commands/keyboard/outdent-node.command';
import { MergeNodesCommand } from '$lib/commands/keyboard/merge-nodes.command';
import { NavigateUpCommand } from '$lib/commands/keyboard/navigate-up.command';
import { NavigateDownCommand } from '$lib/commands/keyboard/navigate-down.command';
import { FormatTextCommand } from '$lib/commands/keyboard/format-text.command';
import { CursorPositioningService } from '$lib/services/cursor-positioning-service';
import {
  focusManager,
  type EditSelection,
  type EditSurface
} from '$lib/services/focus-manager.svelte';
import { pluginRegistry } from '$lib/plugins/plugin-registry';
import { navigationStore } from '$lib/stores/navigation.svelte';
import { untrack } from 'svelte';
import { TextareaCaretMirror, isSameRow } from './textarea-caret-geometry';
import {
  PatternState,
  type NodeCreationSource
} from '$lib/state/pattern-state.svelte';
import {
  mapViewPositionToEditPosition,
  stripAllMarkdown
} from '$lib/utils/view-edit-mapper';

// Module-level command singletons - created once and reused
const KEYBOARD_COMMANDS = {
  createNode: new CreateNodeCommand(),
  indent: new IndentNodeCommand(),
  outdent: new OutdentNodeCommand(),
  mergeUp: new MergeNodesCommand(),
  navigateUp: new NavigateUpCommand(),
  navigateDown: new NavigateDownCommand(),
  formatBold: new FormatTextCommand('bold'),
  formatItalic: new FormatTextCommand('italic')
};

/**
 * Trigger context for autocomplete/commands
 */
export interface TriggerContext {
  trigger: '@' | '/' | '[[';
  query: string;
  startPosition: number;
  endPosition: number;
  element?: HTMLElement;
  isValid?: boolean;
}

export interface TextareaControllerEvents {
  contentChanged: (content: string, cursorPosition: number) => void;
  focus: () => void;
  blur: () => void;
  createNewNode: (data: {
    afterNodeId: string;
    nodeType: string;
    currentContent?: string;
    newContent?: string;
    originalContent?: string;
    cursorAtBeginning?: boolean;
    insertAtBeginning?: boolean;
    focusOriginalNode?: boolean;
    newNodeCursorPosition?: number;
  }) => void;
  indentNode: (data: { nodeId: string }) => void;
  outdentNode: (data: { nodeId: string }) => void;
  navigateArrow: (data: { nodeId: string; direction: 'up' | 'down'; pixelOffset: number }) => void;
  combineWithPrevious: (data: { nodeId: string; currentContent: string }) => void;
  deleteNode: (data: { nodeId: string }) => void;
  directSlashCommand: (data: {
    command: string;
    nodeType: string;
    cursorPosition?: number;
  }) => void;
  // @ Trigger System Events
  triggerDetected: (data: {
    triggerContext: TriggerContext;
    cursorPosition: { x: number; y: number };
  }) => void;
  triggerHidden: () => void;
  nodeReferenceSelected: (data: { nodeId: string; nodeTitle: string }) => void;
  // / Slash Command System Events
  slashCommandDetected: (data: {
    commandContext: SlashCommandContext;
    cursorPosition: { x: number; y: number };
  }) => void;
  slashCommandHidden: () => void;
  slashCommandSelected: (data: {
    command: {
      content: string;
      nodeType: string;
      headerLevel?: number;
    };
  }) => void;
  // Node Type Conversion Events
  nodeTypeConversionDetected: (data: {
    nodeId: string;
    newNodeType: string;
    cleanedContent: string;
    cursorPosition: number; // Cursor position at time of conversion
  }) => void;
}

export interface TextareaControllerConfig {
  allowMultiline?: boolean;
}

/**
 * TextareaController state interface
 */
export interface TextareaControllerState {
  // Dropdown state
  slashCommandDropdownActive: boolean;
  autocompleteDropdownActive: boolean;
  // Expose as getters for external access
  getMarkdownContent(): string;
  getCursorPosition(): number;
  isAtFirstLine(): boolean;
  isAtLastLine(): boolean;
  getCurrentColumn(): number;
  getCurrentPixelOffset(): number;
  // Methods
  initialize(content: string): void;
  focus(): void;
  setCursorPosition(position: number): void;
  updateContent(content: string): void;
  adjustHeight(): void;
  positionCursorAtLineBeginning(lineNumber?: number, skipSyntax?: boolean): void;
  enterFromArrowNavigation(direction: 'up' | 'down', pixelOffset: number): void;
  setSlashCommandDropdownActive(active: boolean): void;
  setAutocompleteDropdownActive(active: boolean): void;
  insertNodeReference(nodeId: string, title?: string): void;
  insertSlashCommand(content: string, skipDetection: boolean, targetNodeType?: string): number;
  toggleFormatting(marker: string): void;
  isProcessingInput(): boolean;
  getCursorPositionInMarkdown(): number;
  convertHtmlToTextWithNewlines(html: string): string;
  prepareForArrowNavigation(): void;
  updateNodeType(newNodeType: string): void;
  destroy(): void;
}

/**
 * Create a reactive textarea controller
 * Props are passed as getter functions for fine-grained reactivity
 */

// Keep track of command registration state
let keyboardCommandsRegistered = false;

// Module-level services and state
const cursorService = CursorPositioningService.getInstance();
const MAX_QUERY_LENGTH = 100;

// TextareaController - Core implementation class
// Can be used directly in tests with 'new TextareaController(...)'
// Or used reactively via createTextareaController() factory in components
export class TextareaController implements EditSurface {
    public element: HTMLTextAreaElement;
    private nodeId: string;
    private nodeType: string;
    private paneId: string;
    /**
     * Config getter - reads current config on-demand
     * Eliminates the need for config sync $effect by reading from getter
     * Tests can pass simple functions: () => ({ allowMultiline: true })
     */
    private getConfig: () => TextareaControllerConfig;
    public events: TextareaControllerEvents;

    private isInitialized: boolean = false;
    /**
     * Pattern state machine - manages pattern detection lifecycle
     * Replaces the old nodeTypeSetViaPattern boolean flag
     */
    private patternState: PatternState;
    private lastKnownPixelOffset: number = 0;
    private measurementElement: HTMLSpanElement | null = null;

    public slashCommandDropdownActive: boolean = false;
    public autocompleteDropdownActive: boolean = false;

    private slashCommandSession: { startPosition: number; active: boolean } | null = null;
    private mentionSession: { startPosition: number; active: boolean } | null = null;

    private skipPatternDetection: boolean = false;
    private focusedViaArrowNavigation: boolean = false;

    private boundHandleFocus = this.handleFocus.bind(this);
    private boundHandleBlur = this.handleBlur.bind(this);
    private boundHandleInput = this.handleInput.bind(this);
    private boundHandleKeyDown = this.handleKeyDown.bind(this);
    private boundRecordSelection = this.recordSelection.bind(this);

    constructor(
      element: HTMLTextAreaElement,
      nodeId: string,
      nodeType: string,
      paneId: string,
      events: TextareaControllerEvents,
      /**
       * Config getter - reads current config on-demand
       * Pass a function that returns the config object
       * Factory passes reactive getter, tests pass simple functions
       */
      getConfig: () => TextareaControllerConfig = () => ({}),
      /**
       * Creation source for pattern state
       * - 'user': User created node (patterns can be detected)
       * - 'pattern': Node created via pattern detection (can revert to text)
       * - 'inherited': Node inherits type from parent (reverts only if the plugin's canRevert allows)
       * If not provided, inferred from the caret request of the node's edit session
       */
      creationSource?: NodeCreationSource
    ) {
      this.element = element;
      this.nodeId = nodeId;
      this.nodeType = nodeType;
      this.paneId = paneId;
      this.events = events;
      // Store config getter - reads on-demand instead of via $effect
      this.getConfig = getConfig;

      // The creation source follows the caret request that opened or retargeted this
      // node's session: an Enter that inherits the parent's type, or a conversion.
      const cursorType = focusManager.sessionFor(nodeId, paneId)?.caret?.type;
      const isTypeConversion = cursorType === 'node-type-conversion';
      const isInheritedType = cursorType === 'inherited-type';

      // Determine creation source:
      // - 'inherited': Enter key on typed node (reverts only if the plugin's canRevert allows)
      // - 'pattern': Pattern detection conversion (can revert)
      // - 'user': Default (patterns can be detected)
      let effectiveSource: NodeCreationSource;
      if (creationSource) {
        effectiveSource = creationSource;
      } else if (isInheritedType && !isA(nodeType, 'text')) {
        effectiveSource = 'inherited';
      } else if (isTypeConversion && !isA(nodeType, 'text')) {
        effectiveSource = 'pattern';
      } else {
        effectiveSource = 'user';
      }

      // For pattern-detected and inherited nodes, lookup the plugin to respect its canRevert setting
      // This fixes bugs where:
      // 1. Inherited task nodes would revert to text on first keystroke (legacy canRevert fallback)
      // 2. Pattern-detected nodes (e.g., quote-block) couldn't revert because plugin wasn't set
      const plugin =
        (effectiveSource === 'inherited' || effectiveSource === 'pattern')
          ? pluginRegistry.getPlugin(nodeType) ?? undefined
          : undefined;

      this.patternState = new PatternState(effectiveSource, plugin);

      (this.element as unknown as { _textareaController: TextareaController })._textareaController =
        this;

      this.registerKeyboardCommands();
      this.setupEventListeners();
    }

    /**
     * Config getter - reads from getConfig() on-demand
     * This eliminates the config sync $effect by reading reactively
     */
    private get config(): TextareaControllerConfig {
      return { allowMultiline: false, ...this.getConfig() };
    }

    private registerKeyboardCommands(): void {
      if (keyboardCommandsRegistered) {
        return;
      }

      const registry = KeyboardCommandRegistry.getInstance();

      registry.register({ key: 'Enter' }, KEYBOARD_COMMANDS.createNode);
      registry.register({ key: 'Tab' }, KEYBOARD_COMMANDS.indent);
      registry.register({ key: 'Tab', shift: true }, KEYBOARD_COMMANDS.outdent);
      registry.register({ key: 'Backspace' }, KEYBOARD_COMMANDS.mergeUp);

      registry.register({ key: 'ArrowUp' }, KEYBOARD_COMMANDS.navigateUp);
      registry.register({ key: 'ArrowDown' }, KEYBOARD_COMMANDS.navigateDown);

      registry.register({ key: 'b', meta: true }, KEYBOARD_COMMANDS.formatBold);
      registry.register({ key: 'b', ctrl: true }, KEYBOARD_COMMANDS.formatBold);
      registry.register({ key: 'i', meta: true }, KEYBOARD_COMMANDS.formatItalic);
      registry.register({ key: 'i', ctrl: true }, KEYBOARD_COMMANDS.formatItalic);

      keyboardCommandsRegistered = true;
    }

    // NOTE: updateConfig() REMOVED
    // Config is now read on-demand via the config getter, which calls getConfig()
    // The $effect that previously synced config changes is eliminated
    // Config updates now automatically reflect when getConfig() returns new values

    /**
     * Show the node in this textarea. When the node is in session in this pane, the
     * textarea attaches to the session: it shows the session's draft (the store's
     * `content` when the session has none yet) and applies the session's caret request
     * or selection. Otherwise it shows `content`.
     */
    public initialize(content: string): void {
      if (this.isInitialized) {
        return;
      }

      // The value is written before the textarea attaches, so a select event the write
      // fires is not recorded over the session's selection.
      const shown = focusManager.sessionFor(this.nodeId, this.paneId)?.draft ?? content;
      this.element.value = shown;
      const session = focusManager.attachSurface(this.nodeId, this.paneId, this, content);

      // A non-text node whose content matches its type's pattern can revert to text when
      // the pattern is deleted. A conversion already set the pattern state at construction.
      if (!isA(this.nodeType, 'text') && session?.caret?.type !== 'node-type-conversion') {
        const detection = pluginRegistry.detectPatternInContent(shown);
        if (detection && detection.config.targetNodeType === this.nodeType) {
          this.patternState.setPluginPatternExists(detection.plugin);
        }
      }

      this.isInitialized = true;
      this.adjustHeight();

      if (session) {
        this.applySessionPlacement();
      }
    }

    /**
     * Apply the session's caret request, turning it into the session's selection, or
     * restore the selection a previous textarea of the session left. Does nothing unless
     * this textarea is the session's attached surface.
     */
    public applySessionPlacement(): void {
      const session = focusManager.sessionFor(this.nodeId, this.paneId);
      if (!session || session.surface !== this) return;

      const caret = session.caret;
      session.caret = null;
      if (caret) {
        switch (caret.type) {
          case 'default':
            this.focus();
            this.positionCursorAtLineBeginning(0, caret.skipSyntax ?? true);
            break;
          case 'line-column':
            this.focus();
            this.positionCursorAtLineBeginning(caret.line, caret.skipSyntax ?? true);
            break;
          case 'arrow-navigation':
            this.enterFromArrowNavigation(caret.direction, caret.pixelOffset);
            break;
          case 'absolute':
          case 'node-type-conversion':
          case 'inherited-type':
            this.focus();
            this.setCursorPosition(caret.position);
            break;
        }
      } else {
        this.focus();
        const length = this.element.value.length;
        const selection = session.selection ?? { start: length, end: length, direction: 'none' };
        this.element.setSelectionRange(
          Math.min(selection.start, length),
          Math.min(selection.end, length),
          selection.direction
        );
      }
      session.selection = this.readSelection();
    }

    /** Show the session's draft after the session accepted a remote change. */
    public showDraft(): void {
      const session = focusManager.sessionFor(this.nodeId, this.paneId);
      if (!session || session.surface !== this || session.draft === null) return;
      this.element.value = session.draft;
      this.adjustHeight();
      if (session.selection) {
        this.element.setSelectionRange(
          session.selection.start,
          session.selection.end,
          session.selection.direction
        );
      }
    }

    private readSelection(): EditSelection {
      return {
        start: this.element.selectionStart,
        end: this.element.selectionEnd,
        direction: this.element.selectionDirection ?? 'none'
      };
    }

    private recordSelection(): void {
      focusManager.recordSelection(this, this.readSelection());
    }

    /**
     * Show store content in a textarea that is not in session. A textarea in session is
     * uncontrolled: the factory does not call this for it.
     */
    public updateContent(content: string): void {
      if (this.element.value === content) {
        return;
      }

      // Setting element.value moves the caret to the end; keep it where it was.
      const cursorPosition = this.element.selectionStart;
      const cursorEnd = this.element.selectionEnd;

      this.element.value = content;
      this.adjustHeight();

      this.element.setSelectionRange(
        Math.min(cursorPosition, content.length),
        Math.min(cursorEnd, content.length)
      );
    }

    public updateNodeType(newNodeType: string): void {
      this.nodeType = newNodeType;
    }

    public prepareForArrowNavigation(): void {
      this.focusedViaArrowNavigation = true;
    }

    public focus(): void {
      // Use preventScroll to avoid browser auto-scrolling when focusing
      // This is critical for:
      // 1. New tab opening - scroll should start at top, not at first focused node
      // 2. Tab switching - scroll position should be restored, not overridden by focus
      // 3. Arrow navigation - maintains scroll state during node-to-node navigation
      this.element.focus({ preventScroll: true });
    }

    public positionCursorAtLineBeginning(lineNumber: number = 0, skipSyntax: boolean = true): void {
      cursorService.setCursorAtBeginningOfLine(this.element, lineNumber, {
        focus: false,
        delay: 0,
        skipSyntax
      });
    }

    public getMarkdownContent(): string {
      return this.element.value;
    }

    public destroy(): void {
      this.removeEventListeners();
      // A textarea removed while it shows a session ends the session unless another
      // textarea took it over in the same DOM update (that one has attached by the time
      // this runs). WebKit fires no blur on removal, so the blur handler cannot do this.
      globalThis.queueMicrotask(() => {
        focusManager.closeFromSurface(this);
      });
      delete (this.element as unknown as { _textareaController?: TextareaController })
        ._textareaController;
      if (this.measurementElement && this.measurementElement.parentNode) {
        this.measurementElement.parentNode.removeChild(this.measurementElement);
        this.measurementElement = null;
      }
    }

    private setupEventListeners(): void {
      this.element.addEventListener('focus', this.boundHandleFocus);
      this.element.addEventListener('blur', this.boundHandleBlur);
      this.element.addEventListener('input', this.boundHandleInput);
      this.element.addEventListener('keydown', this.boundHandleKeyDown);
      this.element.addEventListener('keyup', this.boundRecordSelection);
      this.element.addEventListener('mouseup', this.boundRecordSelection);
      this.element.addEventListener('select', this.boundRecordSelection);
    }

    private removeEventListeners(): void {
      this.element.removeEventListener('focus', this.boundHandleFocus);
      this.element.removeEventListener('blur', this.boundHandleBlur);
      this.element.removeEventListener('input', this.boundHandleInput);
      this.element.removeEventListener('keydown', this.boundHandleKeyDown);
      this.element.removeEventListener('keyup', this.boundRecordSelection);
      this.element.removeEventListener('mouseup', this.boundRecordSelection);
      this.element.removeEventListener('select', this.boundRecordSelection);
    }

    public adjustHeight(): void {
      this.element.style.height = 'auto';
      this.element.style.height = `${this.element.scrollHeight}px`;
    }

    public setCursorPosition(position: number): void {
      this.element.selectionStart = position;
      this.element.selectionEnd = position;
    }

    public getCursorPosition(): number {
      return this.element.selectionStart;
    }

    private isAtStart(): boolean {
      return this.element.selectionStart === 0;
    }

    private isAtEnd(): boolean {
      return this.element.selectionStart === this.element.value.length;
    }

    /**
     * Whether the caret is on the first VISUAL line: the first hard line, and
     * within it, the first row a soft wrap produces. Only then does ArrowUp
     * leave the node; on any other row the browser moves the caret up a row.
     */
    public isAtFirstLine(): boolean {
      const position = this.element.selectionStart;
      const textBefore = this.element.value.substring(0, position);
      if (textBefore.includes('\n')) return false;
      return this.isOnSameRowAs(position, 0);
    }

    /**
     * Whether the caret is on the last VISUAL line: the last hard line, and
     * within it, the last wrapped row. Only then does ArrowDown leave the node.
     */
    public isAtLastLine(): boolean {
      const position = this.element.selectionStart;
      const content = this.element.value;
      if (content.substring(position).includes('\n')) return false;
      return this.isOnSameRowAs(position, content.length);
    }

    /** Whether two positions on one hard line share a wrapped row. True when
     * layout can't be measured, which degrades to hard-line-only checks. */
    private isOnSameRowAs(position: number, other: number): boolean {
      const mirror = TextareaCaretMirror.create(this.element);
      if (!mirror) return true;
      try {
        const a = mirror.pointAt(position);
        const b = mirror.pointAt(other);
        return a === null || b === null || isSameRow(a, b);
      } finally {
        mirror.dispose();
      }
    }

    public getCurrentColumn(): number {
      const position = this.element.selectionStart;
      const textBefore = this.element.value.substring(0, position);
      const lastNewline = textBefore.lastIndexOf('\n');
      return lastNewline === -1 ? position : position - lastNewline - 1;
    }

    public getCurrentPixelOffset(): number {
      const position = this.element.selectionStart;

      // Offset within the caret's wrapped row. Measuring from the hard line's
      // start instead would put a caret on a later row far to the right.
      const mirror = TextareaCaretMirror.create(this.element);
      if (mirror) {
        try {
          const point = mirror.pointAt(position);
          if (point) {
            this.lastKnownPixelOffset =
              this.element.getBoundingClientRect().left + point.left + window.scrollX;
            return this.lastKnownPixelOffset;
          }
        } finally {
          mirror.dispose();
        }
      }

      const content = this.element.value;
      const textBefore = content.substring(0, position);
      const lastNewline = textBefore.lastIndexOf('\n');
      const currentLineStart = lastNewline === -1 ? 0 : lastNewline + 1;
      const textBeforeCursorOnLine = content.substring(currentLineStart, position);

      const rect = this.element.getBoundingClientRect();

      if (!this.measurementElement) {
        this.measurementElement = document.createElement('span');
        const computedStyle = window.getComputedStyle(this.element);
        this.measurementElement.style.cssText = `
          position: absolute;
          visibility: hidden;
          white-space: pre;
          font-family: ${computedStyle.fontFamily};
          font-size: ${computedStyle.fontSize};
          font-weight: ${computedStyle.fontWeight};
          letter-spacing: ${computedStyle.letterSpacing};
          word-spacing: ${computedStyle.wordSpacing};
          line-height: ${computedStyle.lineHeight};
        `;
        document.body.appendChild(this.measurementElement);
      }

      // Measure the ACTUAL text before cursor (including markdown syntax)
      // This gives us the true visual position of the cursor on screen
      this.measurementElement.textContent = textBeforeCursorOnLine;
      const textWidth = this.measurementElement.getBoundingClientRect().width;

      this.lastKnownPixelOffset = rect.left + textWidth + window.scrollX;
      return this.lastKnownPixelOffset;
    }

    public enterFromArrowNavigation(direction: 'up' | 'down', pixelOffset: number): void {
      const rect = this.element.getBoundingClientRect();
      const relativeOffset = pixelOffset - (rect.left + window.scrollX);
      const wrappedPosition = this.findEntryPositionOnEdgeRow(direction, relativeOffset);
      if (wrappedPosition !== null) {
        this.focus();
        this.setCursorPosition(wrappedPosition);
        return;
      }

      const content = this.element.value;
      const lines = content.split('\n');

      const lineIndex = direction === 'up' ? lines.length - 1 : 0;
      const targetLine = lines[lineIndex];

      // The pixelOffset represents the VISUAL cursor position from source's EDIT mode
      // But the target node displays in VIEW mode first, then switches to EDIT mode
      // So we need to:
      // 1. Find the column in VIEW text that matches the pixel offset
      // 2. Map that view column to an edit column (accounting for syntax that will appear)

      // Get the view text (what user sees in display mode - no syntax)
      const viewLine = stripAllMarkdown(targetLine);

      // Find column in view text that matches the pixel offset
      const viewColumn = this.findColumnForPixelOffset(viewLine, relativeOffset);

      // Map view column to edit column (accounting for markdown syntax)
      const editColumn = mapViewPositionToEditPosition(viewColumn, viewLine, targetLine);

      // Calculate absolute position
      let position = 0;
      for (let i = 0; i < lineIndex; i++) {
        position += lines[i].length + 1;
      }
      position += editColumn;

      this.focus();
      this.setCursorPosition(position);
    }

    /**
     * The caret position for entering this node by arrow key: on the last
     * visual row when coming up from below, the first when coming down from
     * above, at the position whose horizontal offset is nearest
     * `relativeOffset`. Measured on the text as the textarea lays it out, so
     * a soft-wrapped line is entered on its edge row rather than wherever the
     * offset falls along the whole unwrapped line. Null when layout can't be
     * measured.
     */
    private findEntryPositionOnEdgeRow(
      direction: 'up' | 'down',
      relativeOffset: number
    ): number | null {
      const mirror = TextareaCaretMirror.create(this.element);
      if (!mirror) return null;
      try {
        const content = this.element.value;
        const edge = direction === 'up' ? content.length : 0;
        const edgePoint = mirror.pointAt(edge);
        if (!edgePoint) return null;

        // Positions on a hard line map to rows in non-decreasing order, so
        // the edge row is a contiguous range: binary-search its far end.
        const onEdgeRow = (position: number): boolean => {
          const point = mirror.pointAt(position);
          return point !== null && isSameRow(point, edgePoint);
        };
        let rowStart = edge;
        let rowEnd = edge;
        if (direction === 'up') {
          let low = content.lastIndexOf('\n') + 1;
          let high = edge;
          while (low < high) {
            const mid = Math.floor((low + high) / 2);
            if (onEdgeRow(mid)) high = mid;
            else low = mid + 1;
          }
          rowStart = low;
        } else {
          const newline = content.indexOf('\n');
          let low = edge;
          let high = newline === -1 ? content.length : newline;
          while (low < high) {
            const mid = Math.ceil((low + high) / 2);
            if (onEdgeRow(mid)) low = mid;
            else high = mid - 1;
          }
          rowEnd = low;
        }

        // Offsets increase along a row: find the first position at or past
        // the target, then take it or its predecessor, whichever is nearer.
        const leftOf = (position: number): number => mirror.pointAt(position)?.left ?? 0;
        let low = rowStart;
        let high = rowEnd;
        while (low < high) {
          const mid = Math.floor((low + high) / 2);
          if (leftOf(mid) < relativeOffset) low = mid + 1;
          else high = mid;
        }
        if (
          low > rowStart &&
          Math.abs(leftOf(low - 1) - relativeOffset) <= Math.abs(leftOf(low) - relativeOffset)
        ) {
          return low - 1;
        }
        return low;
      } finally {
        mirror.dispose();
      }
    }

    /**
     * Find the column position in a line that best matches a target pixel offset
     * Uses binary search with proper text measurement for accurate positioning
     */
    private findColumnForPixelOffset(line: string, targetPixelOffset: number): number {
      if (line.length === 0 || targetPixelOffset <= 0) {
        return 0;
      }

      // Create or reuse measurement element with textarea's font styles
      // In test environments (Happy-DOM), getComputedStyle may not be available
      // In that case, fall back to approximate character width
      if (!this.measurementElement) {
        this.measurementElement = document.createElement('span');

        // Check if getComputedStyle is available (browser environment)
        if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
          try {
            const computedStyle = window.getComputedStyle(this.element);
            this.measurementElement.style.cssText = `
              position: absolute;
              visibility: hidden;
              white-space: pre;
              font-family: ${computedStyle.fontFamily};
              font-size: ${computedStyle.fontSize};
              font-weight: ${computedStyle.fontWeight};
              letter-spacing: ${computedStyle.letterSpacing};
              word-spacing: ${computedStyle.wordSpacing};
              line-height: ${computedStyle.lineHeight};
            `;
            document.body.appendChild(this.measurementElement);
          } catch {
            // getComputedStyle failed, use fallback
            this.measurementElement = null;
          }
        } else {
          // Test environment - getComputedStyle not available
          this.measurementElement = null;
        }
      }

      // If measurement element is not available, use approximate calculation
      // This provides reasonable behavior in test environments
      if (!this.measurementElement) {
        const approximateCharWidth = 8; // Average monospace character width
        const approximateColumn = Math.max(0, Math.round(targetPixelOffset / approximateCharWidth));
        return Math.min(approximateColumn, line.length);
      }

      // Binary search for the best column position
      let low = 0;
      let high = line.length;
      let bestColumn = 0;
      let bestDiff = Infinity;

      while (low <= high) {
        const mid = Math.floor((low + high) / 2);
        this.measurementElement.textContent = line.substring(0, mid);
        const width = this.measurementElement.getBoundingClientRect().width;
        const diff = Math.abs(width - targetPixelOffset);

        if (diff < bestDiff) {
          bestDiff = diff;
          bestColumn = mid;
        }

        if (width < targetPixelOffset) {
          low = mid + 1;
        } else if (width > targetPixelOffset) {
          high = mid - 1;
        } else {
          // Exact match
          return mid;
        }
      }

      return bestColumn;
    }

    private handleFocus(): void {
      this.events.focus();
    }

    private handleBlur(): void {
      if (this.mentionSession?.active) {
        this.events.triggerHidden();
        this.mentionSession = null;
      }

      if (this.slashCommandSession?.active) {
        this.events.slashCommandHidden();
        this.slashCommandSession = null;
      }

      // Only the textarea attached to the session ends it. In Chromium a focused textarea
      // also blurs synchronously while its row is being removed (a re-render or a type
      // conversion); when the row's next textarea mounts in that same DOM update, it
      // attaches to the session and this close does nothing. So the close waits until
      // that update has finished. Removal itself is handled in destroy().
      globalThis.queueMicrotask(() => {
        focusManager.closeFromSurface(this);
      });
      this.events.blur();
    }

    private handleInput(): void {
      const content = this.element.value;
      const cursorPosition = this.element.selectionStart ?? content.length;

      focusManager.recordEdit(this, content, this.readSelection());

      this.events.contentChanged(content, cursorPosition);

      this.adjustHeight();

      if (!this.skipPatternDetection) {
        this.detectPatterns();
      }

      this.skipPatternDetection = false;
    }

    private async handleKeyDown(event: KeyboardEvent): Promise<void> {
      const registry = KeyboardCommandRegistry.getInstance();

      if (this.slashCommandDropdownActive) {
        if (['Enter', 'Escape', 'ArrowUp', 'ArrowDown'].includes(event.key)) {
          return;
        }
      }

      if (this.autocompleteDropdownActive) {
        if (['Enter', 'Escape', 'ArrowUp', 'ArrowDown'].includes(event.key)) {
          return;
        }
      }

      const context = this.buildKeyboardContext(event);
      const handled = await registry.execute(event, this, context);

      if (handled) {
        return;
      }

      if (event.key === 'Enter' && event.shiftKey) {
        if (this.config.allowMultiline) {
          return;
        } else {
          event.preventDefault();
          return;
        }
      }
    }

    private buildKeyboardContext(event: KeyboardEvent): Record<string, unknown> {
      const currentTabState = navigationStore.state;
      const activePaneId = currentTabState.activePaneId;

      return {
        event,
        controller: this,
        nodeId: this.nodeId,
        nodeType: this.nodeType,
        paneId: this.paneId,
        content: this.element.value,
        cursorPosition: this.getCursorPosition(),
        selection: window.getSelection(),
        allowMultiline: this.config.allowMultiline,
        metadata: {
          activePaneId
        }
      };
    }

    private detectPatterns(): void {
      const content = this.element.value;
      const position = this.getCursorPosition();

      this.detectMentionTrigger(content, position);
      this.detectSlashCommandTrigger(content, position);
      this.detectNodeTypeConversion(content);
    }

    private detectMentionTrigger(content: string, position: number): void {
      const textBefore = content.substring(0, position);
      const atIndex = textBefore.lastIndexOf('@');

      if (atIndex === -1) {
        if (this.mentionSession?.active) {
          this.events.triggerHidden();
          this.mentionSession = null;
        }
        return;
      }

      const query = textBefore.substring(atIndex + 1);

      const charBefore = atIndex > 0 ? textBefore[atIndex - 1] : ' ';
      const isAtWordBoundary = /\s/.test(charBefore) || atIndex === 0;

      if (!isAtWordBoundary || query.length > MAX_QUERY_LENGTH) {
        if (this.mentionSession?.active) {
          this.events.triggerHidden();
          this.mentionSession = null;
        }
        return;
      }

      if (!this.mentionSession || !this.mentionSession.active) {
        this.mentionSession = { startPosition: atIndex, active: true };
      }

      const cursorCoords = this.getCursorCoordinates();

      this.events.triggerDetected({
        triggerContext: {
          trigger: '@',
          query: query,
          startPosition: atIndex,
          endPosition: position,
          element: this.element,
          isValid: true
        },
        cursorPosition: cursorCoords
      });
    }

    private detectSlashCommandTrigger(content: string, position: number): void {
      const textBefore = content.substring(0, position);
      const slashIndex = textBefore.lastIndexOf('/');

      if (slashIndex === -1) {
        if (this.slashCommandSession?.active) {
          this.events.slashCommandHidden();
          this.slashCommandSession = null;
        }
        return;
      }

      const query = textBefore.substring(slashIndex + 1);

      const charBefore = slashIndex > 0 ? textBefore[slashIndex - 1] : '\n';
      const isAtLineStart = charBefore === '\n' || slashIndex === 0;
      const isAfterWhitespace = /\s/.test(charBefore);

      if ((!isAtLineStart && !isAfterWhitespace) || query.includes(' ') || query.length > 50) {
        if (this.slashCommandSession?.active) {
          this.events.slashCommandHidden();
          this.slashCommandSession = null;
        }
        return;
      }

      if (!this.slashCommandSession || !this.slashCommandSession.active) {
        this.slashCommandSession = { startPosition: slashIndex, active: true };
      }

      const cursorCoords = this.getCursorCoordinates();

      this.events.slashCommandDetected({
        commandContext: {
          trigger: '/',
          query: query,
          startPosition: slashIndex,
          endPosition: position,
          element: this.element,
          isValid: true,
          metadata: {}
        },
        cursorPosition: cursorCoords
      });
    }

    private detectNodeTypeConversion(content: string): void {
      // All nodes should detect pattern changes - inherited nodes behave the same
      // as pattern-detected nodes for reversion (user clarification)
      const detection = pluginRegistry.detectPatternInContent(content);

      if (detection) {
        const { plugin, config, match } = detection;

        if (this.nodeType === config.targetNodeType) {
          // Node type already matches - record pattern for reversion capability
          this.patternState.setPluginPatternExists(plugin);
          return;
        }

        const cursorPosition =
          config.desiredCursorPosition !== undefined
            ? config.desiredCursorPosition
            : this.getCursorPosition();

        let cleanedContent: string;
        if (config.contentTemplate) {
          cleanedContent = config.contentTemplate;
        } else if (config.cleanContent) {
          cleanedContent = content.replace(match[0], '');
        } else {
          cleanedContent = content;
        }

        untrack(() => {
          this.events.nodeTypeConversionDetected({
            nodeId: this.nodeId,
            newNodeType: config.targetNodeType,
            cleanedContent: cleanedContent,
            cursorPosition: cursorPosition
          });

          this.nodeType = config.targetNodeType;
          // Record pattern match for reversion capability
          this.patternState.recordPluginPatternMatch(plugin);
        });
      } else if (!isA(this.nodeType, 'text') && this.patternState.canRevert) {
        // No pattern detected and node is not text - revert to text
        // This handles both pattern-detected and inherited nodes when syntax is deleted
        // e.g., "# Hello" -> "#Hello" (space deleted, no longer matches header pattern)
        //
        // IMPORTANT: Only revert if canRevert is true. Patterns with cleanContent: true
        // (like tasks) intentionally remove their syntax, so they should NOT revert
        // just because the pattern no longer matches.
        const cursorPosition = this.getCursorPosition();

        untrack(() => {
          this.events.nodeTypeConversionDetected({
            nodeId: this.nodeId,
            newNodeType: 'text',
            cleanedContent: content,
            cursorPosition: cursorPosition
          });

          this.nodeType = 'text';
          // Reset pattern state to user mode (enables future pattern detection)
          this.patternState.resetToUser();
        });
      }
    }

    private getCursorCoordinates(): { x: number; y: number } {
      const rect = this.element.getBoundingClientRect();

      const position = this.getCursorPosition();
      const textBefore = this.element.value.substring(0, position);
      const lines = textBefore.split('\n');
      const lineNumber = lines.length - 1;
      const lineHeight = 24;

      return {
        x: rect.left,
        y: rect.top + lineNumber * lineHeight + lineHeight
      };
    }

    public setSlashCommandDropdownActive(active: boolean): void {
      this.slashCommandDropdownActive = active;
    }

    public setAutocompleteDropdownActive(active: boolean): void {
      this.autocompleteDropdownActive = active;
    }

    public insertNodeReference(nodeId: string, title?: string): void {
      if (!this.mentionSession) return;

      const content = this.element.value;
      const before = content.substring(0, this.mentionSession.startPosition);
      const after = content.substring(this.getCursorPosition());

      // Use title as display text, falling back to empty (will show nodeId in view mode)
      const displayText = title || '';
      const reference = `[${displayText}](nodespace://${nodeId})`;
      const newContent = before + reference + after;

      this.element.value = newContent;
      const newCursorPosition = before.length + reference.length;
      this.setCursorPosition(newCursorPosition);

      this.mentionSession = null;
      focusManager.recordEdit(this, newContent, this.readSelection());
      this.events.contentChanged(newContent, newCursorPosition);
      this.adjustHeight();
    }

    public insertSlashCommand(
      content: string,
      skipDetection: boolean,
      _targetNodeType?: string
    ): number {
      if (!this.slashCommandSession) return 0;

      this.skipPatternDetection = skipDetection;

      const currentContent = this.element.value;
      const before = currentContent.substring(0, this.slashCommandSession.startPosition);
      const after = currentContent.substring(this.getCursorPosition());

      const newContent = before + content + after;
      const cursorPosition = before.length + content.length;

      this.element.value = newContent;
      this.setCursorPosition(cursorPosition);

      this.slashCommandSession = null;
      focusManager.recordEdit(this, newContent, this.readSelection());
      this.events.contentChanged(newContent, cursorPosition);
      this.adjustHeight();

      return cursorPosition;
    }

    public toggleFormatting(marker: string): void {
      const start = this.element.selectionStart;
      const end = this.element.selectionEnd;
      const content = this.element.value;

      if (start === end) {
        return;
      }

      const selectedText = content.substring(start, end);
      const before = content.substring(0, start);
      const after = content.substring(end);

      const markerLength = marker.length;
      const isFormatted = before.endsWith(marker) && after.startsWith(marker);

      let newContent: string;
      let newCursorStart: number;
      let newCursorEnd: number;

      if (isFormatted) {
        newContent =
          before.substring(0, before.length - markerLength) +
          selectedText +
          after.substring(markerLength);
        newCursorStart = start - markerLength;
        newCursorEnd = end - markerLength;
      } else {
        newContent = before + marker + selectedText + marker + after;
        newCursorStart = start + markerLength;
        newCursorEnd = end + markerLength;
      }

      this.element.value = newContent;
      this.element.selectionStart = newCursorStart;
      this.element.selectionEnd = newCursorEnd;

      focusManager.recordEdit(this, newContent, this.readSelection());
      this.events.contentChanged(newContent, newCursorEnd);
      this.adjustHeight();
    }

    public isProcessingInput(): boolean {
      return this.slashCommandDropdownActive || this.autocompleteDropdownActive;
    }

    public getCursorPositionInMarkdown(): number {
      return this.element.selectionStart;
    }

    public convertHtmlToTextWithNewlines(_html: string): string {
      return this.element.value;
    }

  }

// Re-export NodeCreationSource for use by components
export type { NodeCreationSource } from '$lib/state/pattern-state.svelte';

// Factory function for reactive controller with Svelte 5 runes
export function createTextareaController(
  // Element getter for fine-grained reactivity
  getElement: () => HTMLTextAreaElement | undefined,
  // Props passed as getters
  getNodeId: () => string,
  getNodeType: () => string,
  getPaneId: () => string,
  getContent: () => string,
  getEditableConfig: () => TextareaControllerConfig,
  // Events and config
  events: TextareaControllerEvents,
  /**
   * Pattern state creation source
   * Controls how pattern detection behaves for this node:
   * - 'user': User-created node, patterns can be detected and can revert
   * - 'pattern': Created via pattern detection, can revert to text
   * - 'inherited': Inherited type from parent (Enter key), reverts only if the plugin's canRevert allows
   * If not provided, inferred from the caret request of the node's edit session
   */
  creationSource?: NodeCreationSource
): TextareaControllerState {
  // Internal mutable state (using $state for Svelte 5 reactivity)
  let controller: TextareaController | null = null;

  // The one construction path: when the element appears, create the controller and
  // show the node in it (initialize attaches it to the node's edit session, if any);
  // destroy it when the element goes away or the owning component unmounts. Only the
  // element is tracked: the node id, type, pane and content are read once, here.
  $effect(() => {
    const element = getElement();
    if (!element) return;
    const instance = untrack(() => {
      const created = new TextareaController(
        element,
        getNodeId(),
        getNodeType(),
        getPaneId(),
        events,
        // Passed as a getter: the controller reads the config on demand.
        getEditableConfig,
        creationSource
      );
      created.initialize(getContent() ?? '');
      return created;
    });
    controller = instance;
    return () => {
      instance.destroy();
      if (controller === instance) controller = null;
    };
  });

  // Store content reaches the textarea only while the node is not in session in this
  // pane. In session the textarea is uncontrolled: the session's draft is the text, and
  // a remote change reaches it through focusManager.acceptRemoteContent.
  $effect(() => {
    const content = getContent();
    const inSession = focusManager.sessionFor(getNodeId(), getPaneId()) !== null;
    if (controller && content !== undefined && !inSession) {
      untrack(() => controller?.updateContent(content));
    }
  });

  // Config changes need no effect: the controller stores a getConfig getter and
  // reads it on-demand via its private `config` property.

  // Return reactive state interface that delegates to controller
  // This allows base-node.svelte to work with the controller reactively
  // while the factory's internal effects handle prop syncing
  return {
    get slashCommandDropdownActive(): boolean {
      return controller?.slashCommandDropdownActive ?? false;
    },
    set slashCommandDropdownActive(value: boolean) {
      if (controller) {
        controller.slashCommandDropdownActive = value;
      }
    },

    get autocompleteDropdownActive(): boolean {
      return controller?.autocompleteDropdownActive ?? false;
    },
    set autocompleteDropdownActive(value: boolean) {
      if (controller) {
        controller.autocompleteDropdownActive = value;
      }
    },

    getMarkdownContent(): string {
      return controller?.getMarkdownContent() ?? '';
    },

    getCursorPosition(): number {
      return controller?.getCursorPosition() ?? 0;
    },

    isAtFirstLine(): boolean {
      return controller?.isAtFirstLine() ?? false;
    },

    isAtLastLine(): boolean {
      return controller?.isAtLastLine() ?? false;
    },

    getCurrentColumn(): number {
      return controller?.getCurrentColumn() ?? 0;
    },

    getCurrentPixelOffset(): number {
      return controller?.getCurrentPixelOffset() ?? 0;
    },

    focus(): void {
      controller?.focus();
    },

    setCursorPosition(position: number): void {
      controller?.setCursorPosition(position);
    },

    updateContent(content: string): void {
      controller?.updateContent(content);
    },

    initialize(content: string): void {
      controller?.initialize(content);
    },

    adjustHeight(): void {
      controller?.adjustHeight();
    },

    positionCursorAtLineBeginning(lineNumber?: number, skipSyntax?: boolean): void {
      controller?.positionCursorAtLineBeginning(lineNumber, skipSyntax);
    },

    enterFromArrowNavigation(direction: 'up' | 'down', pixelOffset: number): void {
      controller?.enterFromArrowNavigation(direction, pixelOffset);
    },

    setSlashCommandDropdownActive(active: boolean): void {
      if (controller) {
        controller.setSlashCommandDropdownActive(active);
      }
    },

    setAutocompleteDropdownActive(active: boolean): void {
      if (controller) {
        controller.setAutocompleteDropdownActive(active);
      }
    },

    insertNodeReference(nodeId: string, title?: string): void {
      controller?.insertNodeReference(nodeId, title);
    },

    insertSlashCommand(content: string, skipDetection: boolean, targetNodeType?: string): number {
      return controller?.insertSlashCommand(content, skipDetection, targetNodeType) ?? 0;
    },

    toggleFormatting(marker: string): void {
      controller?.toggleFormatting(marker);
    },

    isProcessingInput(): boolean {
      return controller?.isProcessingInput() ?? false;
    },

    getCursorPositionInMarkdown(): number {
      return controller?.getCursorPositionInMarkdown() ?? 0;
    },

    convertHtmlToTextWithNewlines(html: string): string {
      return controller?.convertHtmlToTextWithNewlines(html) ?? '';
    },

    prepareForArrowNavigation(): void {
      controller?.prepareForArrowNavigation();
    },

    updateNodeType(newNodeType: string): void {
      controller?.updateNodeType(newNodeType);
    },

    destroy(): void {
      controller?.destroy();
      controller = null;
    }
  };
}
