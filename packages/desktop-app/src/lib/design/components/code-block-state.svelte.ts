/**
 * The state a code-block row keeps while its node is a code block: the language parsed
 * from the opening fence, the text the editor shows and the view renders, the renderer
 * for highlighting and Mermaid, and the language dropdown and copy button.
 *
 * CodeBlockExtras owns the effects that drive the renderer; CodeBlockView renders its
 * results.
 */

import { focusManager } from '$lib/services/focus-manager.svelte';
import { CodeBlockRenderer } from './code-block-renderer.svelte';
import type { RowNode } from './row-node.svelte';

export const CODE_LANGUAGES = [
  'plaintext',
  'bash',
  'cpp',
  'css',
  'go',
  'html',
  'java',
  'javascript',
  'json',
  'kotlin',
  'markdown',
  'mermaid',
  'php',
  'python',
  'ruby',
  'rust',
  'shell',
  'sql',
  'swift',
  'toml',
  'typescript',
  'yaml'
];

/** Format of an empty code block: opening fence, an empty content line, closing fence. */
export const EMPTY_CODE_BLOCK_TEMPLATE = '```\n\n```';

/** The language named on the opening fence, `plaintext` when none is. */
export function parseCodeLanguage(content: string): string {
  const match = content.match(/^```(\w+)?/);
  return match && match[1] ? match[1].toLowerCase() : 'plaintext';
}

/** The text the editor shows: the opening fence without its language. */
export function extractCodeForEditing(content: string): string {
  return content.replace(/^```\w+/, '```');
}

/** The text the view renders: the fences replaced by empty lines. */
export function extractCodeForDisplay(content: string): string {
  return content.replace(/^```\w*/, '').replace(/```$/, '\n');
}

/** The code between the fences, for the copy button. */
export function extractCodeContent(content: string): string {
  return content.replace(/^```\w*\s*\n?/, '').replace(/\n?```\s*$/, '');
}

export class CodeBlockState {
  readonly language: string;
  readonly editContent: string;
  readonly displayContent: string;
  readonly isEditing: boolean;
  readonly renderer = new CodeBlockRenderer();
  mermaidContainer = $state<HTMLDivElement | null>(null);
  previewContainer = $state<HTMLDivElement | null>(null);
  showLanguageDropdown = $state(false);
  copied = $state(false);

  private readonly row: RowNode;

  constructor(row: RowNode) {
    this.row = row;
    this.language = $derived(parseCodeLanguage(row.content));
    this.editContent = $derived(extractCodeForEditing(row.content));
    this.displayContent = $derived(extractCodeForDisplay(row.content));
    this.isEditing = $derived(focusManager.editingNodeId === row.id);
  }

  get content(): string {
    return this.row.content;
  }

  destroy(): void {
    this.renderer.destroy();
  }
}
