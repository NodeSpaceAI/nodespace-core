/**
 * Surface adapters: what a node's type contributes to the row surface (NodeSurface).
 *
 * A row's textarea stays mounted when the node's type changes, so the type chooses the
 * chrome around it instead of a component that owns it. An adapter holds what each type
 * decides: the props BaseNode receives, the text the editor and the view show, how
 * content, Enter and the icon are handled, the wrapper's class and the extras beside the
 * editor. NodeSurface builds one adapter per type with `createSurfaceAdapter` and
 * replaces it when the type changes ([An explicit edit session owns a focused node's
 * draft and caret](nodespace://502f49b8-b2ec-43a5-b939-86051b5ba5bc)).
 */

import { isA } from '$lib/types/core-node-types';
import { insertQuoteLineBreak } from '$lib/types/quote-block-node';
import {
  ORDERED_LIST_LINE_NUMBER,
  insertOrderedListLineBreak,
  numberOrderedListLines,
  orderedListDisplayLines
} from '$lib/types/ordered-list-node';
import { focusManager } from '$lib/services/focus-manager.svelte';
import { pluginRegistry } from '$lib/plugins/plugin-registry';
import { HAS_RESOLVED_CHARACTER_RE } from '$lib/utils/node-display-title';
import type { NodeState } from '$lib/design/icons/registry';
import type {
  ContentChangedDetail,
  CreateNewNodeDetail,
  NodeCallbackProps
} from './node-row-types';
import type { RowNode } from './row-node.svelte';
import type { TextareaControllerConfig } from './textarea-controller.svelte';
import { deriveTaskState, stripTaskMarker } from './task-state-syntax';
import { CodeBlockState, EMPTY_CODE_BLOCK_TEMPLATE } from './code-block-state.svelte';
import { TableState } from './table-state.svelte';

/** What an adapter reads from its row. */
export interface SurfaceContext {
  nodeId: string;
  row: RowNode;
  /** The callbacks the row's owner passed; read when an event happens. */
  callbacks: () => NodeCallbackProps;
}

/** The chrome that a type renders beside the editor. */
export type SurfaceExtras = 'task' | 'query' | 'date' | 'code' | 'table' | null;

export interface SurfaceAdapter {
  /** Classes of the one wrapper element that every type shares. */
  readonly wrapperClass: string;
  readonly role: string;
  readonly ariaLabel: string | undefined;
  readonly dataNodeType: string | undefined;
  /** The text the editor starts from. */
  readonly content: string;
  /** The text the view shows, when it differs from the content. */
  readonly displayContent: string | undefined;
  readonly editableConfig: TextareaControllerConfig;
  readonly metadata: Record<string, unknown> | undefined;
  readonly readonly: boolean;
  readonly displayContentIsPlaceholder: boolean;
  /** A type's own view of its content, rendered in place of the markdown view. */
  readonly view: 'code' | 'table' | null;
  readonly extras: SurfaceExtras;
  /** Whether the node's pattern and slash-command conversions reach the row's owner. */
  readonly reportsTypeChanges: boolean;
  readonly code?: CodeBlockState;
  readonly table?: TableState;
  /** Whether a typing burst hides the open button. */
  readonly typing: boolean;
  onContentChanged(detail: ContentChangedDetail): void;
  onCreateNewNode(detail: CreateNewNodeDetail): void;
  /** Set for a type whose icon is clicked to change state. */
  readonly onIconClick: (() => void) | undefined;
  onKeydown(event: KeyboardEvent): void;
  onMouseMove(): void;
  destroy(): void;
}

/** Hides a type's open button for a second after each content change. */
class TypingGate {
  active = $state(false);
  private timer: ReturnType<typeof setTimeout> | undefined;

  start(): void {
    this.active = true;
    if (this.timer) clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      this.active = false;
    }, 1000);
  }

  reset(): void {
    if (!this.active) return;
    if (this.timer) clearTimeout(this.timer);
    this.active = false;
  }

  destroy(): void {
    if (this.timer) clearTimeout(this.timer);
  }
}

/** Behaviour every type shares; a type overrides what it decides. */
class BaseAdapter implements SurfaceAdapter {
  protected readonly ctx: SurfaceContext;

  constructor(ctx: SurfaceContext) {
    this.ctx = ctx;
  }

  protected get row(): RowNode {
    return this.ctx.row;
  }

  get wrapperClass(): string {
    return 'node-surface';
  }
  readonly role: string = 'presentation';
  readonly ariaLabel: string | undefined = undefined;
  readonly dataNodeType: string | undefined = undefined;
  get content(): string {
    return this.row.content;
  }
  get displayContent(): string | undefined {
    return undefined;
  }
  readonly editableConfig: TextareaControllerConfig = {};
  get metadata(): Record<string, unknown> | undefined {
    return undefined;
  }
  readonly readonly: boolean = false;
  get displayContentIsPlaceholder(): boolean {
    return false;
  }
  readonly view: 'code' | 'table' | null = null;
  readonly extras: SurfaceExtras = null;
  readonly reportsTypeChanges: boolean = true;
  get typing(): boolean {
    return false;
  }
  readonly onIconClick: (() => void) | undefined = undefined;

  onContentChanged(detail: ContentChangedDetail): void {
    this.ctx.callbacks().onContentChanged?.(detail);
  }
  onCreateNewNode(detail: CreateNewNodeDetail): void {
    this.ctx.callbacks().onCreateNewNode?.(detail);
  }
  onKeydown(_event: KeyboardEvent): void {}
  onMouseMove(): void {}
  destroy(): void {}
}

class TextAdapter extends BaseAdapter {
  readonly editableConfig = { allowMultiline: true };
}

class PersonAdapter extends BaseAdapter {
  readonly editableConfig = { allowMultiline: false };
  readonly readonly = true;

  private readonly title = $derived(this.row.node.title);
  private readonly titleResolved = $derived(
    !!this.title && HAS_RESOLVED_CHARACTER_RE.test(this.title)
  );

  get displayContent(): string {
    return this.titleResolved
      ? (this.title as string)
      : (pluginRegistry.getTitleTemplate(this.row.nodeType) ?? '');
  }
  get displayContentIsPlaceholder(): boolean {
    return !this.titleResolved;
  }
}

class HeaderAdapter extends BaseAdapter {
  private readonly level = $derived(displayHeaderLevel(this.row.content));

  get wrapperClass(): string {
    return `header-node-wrapper header-h${this.level}`;
  }
  get displayContent(): string {
    return this.row.content.replace(/^#{1,6}\s+/, '');
  }
  get metadata(): Record<string, unknown> {
    return { headerLevel: this.level };
  }

  // Headers are single-line: newlines from a multiline conversion or a paste become spaces.
  onContentChanged(detail: ContentChangedDetail): void {
    const content = detail.content.includes('\n')
      ? detail.content.replace(/\n+/g, ' ')
      : detail.content;
    this.ctx.callbacks().onContentChanged?.({ content });
  }
}

/**
 * The header level a header node renders. Unlike markdown-utils' parseHeaderLevel
 * (which answers "is this a header?"), it is lenient: it counts hashes without the
 * trailing space and defaults to 1, because a header node always renders as a level.
 */
function displayHeaderLevel(content: string): number {
  const trimmed = content.trim();
  const withSpace = trimmed.match(/^(#{1,6})\s/);
  if (withSpace) return withSpace[1].length;
  const hashes = trimmed.match(/^(#{1,6})/);
  return hashes ? hashes[1].length : 1;
}

/** A task, and an issue, which extends it. */
class TaskAdapter extends BaseAdapter {
  readonly role = 'group';
  readonly ariaLabel = 'Task node';
  readonly extras = 'task';
  private readonly gate = new TypingGate();
  private readonly taskState = $derived(deriveTaskState(this.row.metadata, this.row.content));

  get wrapperClass(): string {
    return [
      'task-node-wrapper',
      this.taskState === 'completed' && 'task-completed',
      this.gate.active && 'typing'
    ]
      .filter(Boolean)
      .join(' ');
  }
  get metadata(): Record<string, unknown> {
    return { taskState: this.taskState };
  }
  get typing(): boolean {
    return this.gate.active;
  }

  readonly onIconClick = (): void => {
    const next: NodeState =
      this.taskState === 'pending'
        ? 'inProgress'
        : this.taskState === 'inProgress'
          ? 'completed'
          : 'pending';
    const content = this.row.content;
    const cleaned = stripTaskMarker(content);
    // Only report a content change that is one: a redundant update races the status write.
    if (cleaned !== content) this.ctx.callbacks().onContentChanged?.({ content: cleaned });
    this.ctx.callbacks().onTaskStateChanged?.({ nodeId: this.ctx.nodeId, state: next });
  };

  onContentChanged(detail: ContentChangedDetail): void {
    this.gate.start();
    super.onContentChanged(detail);
  }
  onMouseMove(): void {
    this.gate.reset();
  }
  destroy(): void {
    this.gate.destroy();
  }
}

class CheckboxAdapter extends BaseAdapter {
  readonly role = 'group';
  readonly ariaLabel = 'Checkbox node';
  private readonly checked = $derived(
    this.row.content.startsWith('- [x] ') || this.row.content.startsWith('- [X] ')
  );

  get wrapperClass(): string {
    return this.checked ? 'checkbox-node-wrapper checked' : 'checkbox-node-wrapper';
  }
  get displayContent(): string {
    return this.row.content.replace(/^- \[[ xX]\] /, '');
  }
  get metadata(): Record<string, unknown> {
    return { ...this.row.metadata, taskState: this.checked ? 'completed' : 'pending' };
  }

  // The state lives in the content prefix; no property is written.
  readonly onIconClick = (): void => {
    const content = this.row.content;
    const next = this.checked
      ? '- [ ] ' + content.replace(/^- \[[xX]\] /, '')
      : '- [x] ' + content.replace(/^- \[ \] /, '');
    this.ctx.callbacks().onContentChanged?.({ content: next });
  };
}

class QuoteBlockAdapter extends BaseAdapter {
  readonly editableConfig = { allowMultiline: true };

  get wrapperClass(): string {
    return 'quote-block-node-wrapper';
  }
  get displayContent(): string {
    return this.row.content
      .split('\n')
      .map((line) => line.replace(/^>\s?/, ''))
      .join('\n');
  }
  get metadata(): Record<string, unknown> {
    // Quote blocks render inline markdown and block elements such as headings and lists.
    return { disableMarkdown: false, enableBlockElements: true };
  }

  // Shift+Enter inserts a newline and the "> " prefix with the caret after it.
  onKeydown(event: KeyboardEvent): void {
    insertLineBreakOnShiftEnter(event, insertQuoteLineBreak);
  }

  // Enter on a line that is no longer a quote converts the node back to text.
  onCreateNewNode(detail: CreateNewNodeDetail): void {
    if (detail.currentContent && !detail.currentContent.trim().startsWith('>')) {
      detail.currentContent = detail.currentContent
        .split('\n')
        .map((line: string) => line.replace(/^>\s?/, ''))
        .join('\n');
      detail.nodeType = 'text';
    }
    if (isA(detail.nodeType, 'quote-block')) {
      detail.currentContent = this.row.content;
      detail.newContent = '> ';
      detail.newNodeCursorPosition = 2;
    }
    super.onCreateNewNode(detail);
  }
}

class OrderedListAdapter extends BaseAdapter {
  readonly editableConfig = { allowMultiline: true };
  readonly dataNodeType = 'ordered-list';

  get wrapperClass(): string {
    return 'ordered-list-node-wrapper';
  }
  get displayContent(): string {
    return orderedListDisplayLines(this.row.content);
  }
  get metadata(): Record<string, unknown> {
    // Numbers sit in a column of their own, wrapped lines beside them.
    return { disableMarkdown: false, numberedLines: true };
  }

  // Each line keeps the number typed on it, and a line with none gets the next one.
  onContentChanged(detail: ContentChangedDetail): void {
    this.ctx.callbacks().onContentChanged?.({ content: numberOrderedListLines(detail.content) });
  }
  onKeydown(event: KeyboardEvent): void {
    insertLineBreakOnShiftEnter(event, insertOrderedListLineBreak);
  }
  onCreateNewNode(detail: CreateNewNodeDetail): void {
    if (detail.currentContent && !ORDERED_LIST_LINE_NUMBER.test(detail.currentContent.trim())) {
      detail.currentContent = detail.currentContent
        .split('\n')
        .map((line: string) => line.replace(ORDERED_LIST_LINE_NUMBER, ''))
        .join('\n');
      detail.nodeType = 'text';
    }
    super.onCreateNewNode(detail);
  }
}

/**
 * Shift+Enter inserts a line break the type decides, with the caret after it, then tells
 * the controller through an input event. The browser default is cancelled so a bare
 * newline is not inserted too.
 */
function insertLineBreakOnShiftEnter(
  event: KeyboardEvent,
  insert: (_value: string, _start: number, _end: number) => { value: string; caret: number }
): void {
  if (event.key !== 'Enter' || !event.shiftKey) return;
  if (event.isComposing || event.defaultPrevented) return;
  const textarea = event.target as HTMLTextAreaElement;
  if (!(textarea instanceof HTMLTextAreaElement)) return;
  event.preventDefault();
  const result = insert(textarea.value, textarea.selectionStart, textarea.selectionEnd);
  textarea.value = result.value;
  textarea.setSelectionRange(result.caret, result.caret);
  textarea.dispatchEvent(new Event('input', { bubbles: true }));
}

class DateAdapter extends BaseAdapter {
  readonly extras = 'date';
  readonly reportsTypeChanges = false;

  get wrapperClass(): string {
    return 'date-node-viewer';
  }

  private readonly parsed = $derived(parseDate(this.row.content));
  private readonly formatted = $derived(
    this.parsed
      ? this.parsed.toLocaleDateString('en-US', { year: 'numeric', month: 'long', day: 'numeric' })
      : this.row.content
  );

  // The editor shows the formatted date; the stored text is the raw one.
  get content(): string {
    return this.parsed ? `📅 ${this.formatted}` : this.row.content;
  }
  onContentChanged(detail: ContentChangedDetail): void {
    this.ctx.callbacks().onContentChanged?.({ content: detail.content.replace(/^📅\s*/, '') });
  }
}

function parseDate(content: string): Date | null {
  if (!content.trim()) return new Date();
  const dateMatch = content.match(/^\d{4}-\d{2}-\d{2}/);
  if (dateMatch) return new Date(dateMatch[0]);
  const parsed = Date.parse(content.trim());
  return isNaN(parsed) ? null : new Date(parsed);
}

class QueryAdapter extends BaseAdapter {
  readonly role = 'group';
  readonly ariaLabel = 'Query node';
  readonly extras = 'query';
  private readonly gate = new TypingGate();

  get wrapperClass(): string {
    return this.gate.active ? 'query-node-wrapper typing' : 'query-node-wrapper';
  }
  get metadata(): Record<string, unknown> {
    return this.row.metadata;
  }
  get typing(): boolean {
    return this.gate.active;
  }
  onContentChanged(detail: ContentChangedDetail): void {
    this.gate.start();
    super.onContentChanged(detail);
  }
  onMouseMove(): void {
    this.gate.reset();
  }
  destroy(): void {
    this.gate.destroy();
  }
}

class TableAdapter extends BaseAdapter {
  readonly editableConfig = { allowMultiline: true };
  readonly view = 'table';
  readonly extras = 'table';
  readonly table = new TableState();

  get wrapperClass(): string {
    return 'table-node-wrapper';
  }
  get metadata(): Record<string, unknown> {
    return { disableMarkdown: true };
  }
  // Real content, so the editor has multiline text to measure on entry; the view never
  // shows the raw markdown.
  get displayContent(): string {
    return this.row.content;
  }
}

class HorizontalLineAdapter extends BaseAdapter {
  readonly editableConfig = { allowMultiline: false };
  private readonly isEditing = $derived(focusManager.editingNodeId === this.ctx.nodeId);

  get wrapperClass(): string {
    return this.isEditing
      ? 'horizontal-line-node-wrapper'
      : 'horizontal-line-node-wrapper viewing';
  }
  get metadata(): Record<string, unknown> {
    return { disableMarkdown: true };
  }
  get displayContent(): string {
    return this.isEditing ? this.row.content : '';
  }
}

class CodeBlockAdapter extends BaseAdapter {
  readonly editableConfig = { allowMultiline: true };
  readonly view = 'code';
  readonly extras = 'code';
  readonly code: CodeBlockState;

  constructor(ctx: SurfaceContext) {
    super(ctx);
    this.code = new CodeBlockState(ctx.row);
  }

  get wrapperClass(): string {
    return this.code.isEditing && this.code.language === 'mermaid'
      ? 'code-block-node-wrapper mermaid-split'
      : 'code-block-node-wrapper';
  }
  // The editor shows the fence without its language, which the dropdown holds.
  get content(): string {
    return this.code.editContent;
  }
  get displayContent(): string {
    return this.code.displayContent;
  }
  get metadata(): Record<string, unknown> {
    return { language: this.code.language, disableMarkdown: true };
  }

  onContentChanged(detail: ContentChangedDetail): void {
    const withLanguage = detail.content.replace(/^```/, `\`\`\`${this.code.language}`);
    this.ctx.callbacks().onContentChanged?.({ content: withLanguage });
  }

  // No splitting: Enter creates a blank code block below with the caret on its empty line.
  onCreateNewNode(detail: CreateNewNodeDetail): void {
    if (isA(detail.nodeType, 'code-block')) {
      detail.currentContent = this.row.content;
      detail.newContent = EMPTY_CODE_BLOCK_TEMPLATE;
      detail.newNodeCursorPosition = 4;
    }
    super.onCreateNewNode(detail);
  }
}

const ADAPTERS: Record<string, new (_ctx: SurfaceContext) => SurfaceAdapter> = {
  text: TextAdapter,
  header: HeaderAdapter,
  task: TaskAdapter,
  issue: TaskAdapter,
  checkbox: CheckboxAdapter,
  'quote-block': QuoteBlockAdapter,
  'ordered-list': OrderedListAdapter,
  date: DateAdapter,
  person: PersonAdapter,
  query: QueryAdapter,
  table: TableAdapter,
  'horizontal-line': HorizontalLineAdapter,
  'code-block': CodeBlockAdapter
};

/** The adapter for a node type; a type without one is shown as text. */
export function createSurfaceAdapter(nodeType: string, ctx: SurfaceContext): SurfaceAdapter {
  const Adapter = ADAPTERS[nodeType] ?? TextAdapter;
  return new Adapter(ctx);
}
