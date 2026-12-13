/**
 * Type-Safe QuoteBlock Node Wrapper
 *
 * Provides ergonomic, type-safe access to quote block node properties
 * while maintaining the universal Node storage model.
 *
 * @example
 * ```typescript
 * import { Node } from '$lib/types/node';
 * import { QuoteBlockNode, isQuoteBlockNode } from '$lib/types/quote-block-node';
 *
 * // Type guard
 * if (isQuoteBlockNode(node)) {
 *   console.log('This is a quote block');
 * }
 * ```
 */

import type { Node, NodeEnvelope } from './node';
import { isExactly } from './core-node-types';

/**
 * QuoteBlock node interface extending base Node
 *
 * Represents a quote block for displaying quoted text or citations.
 */
export interface QuoteBlockNode extends NodeEnvelope {
  nodeType: 'quote-block';
}

/**
 * Type guard to check if a node is a quote block node
 *
 * @param node - Node to check
 * @returns True if node is a quote block node
 *
 * @example
 * ```typescript
 * if (isQuoteBlockNode(node)) {
 *   // TypeScript knows node is QuoteBlockNode here
 *   console.log('Quote content:', node.content);
 * }
 * ```
 */
export function isQuoteBlockNode(node: Node): node is QuoteBlockNode {
  return isExactly(node.nodeType, 'quote-block');
}

/**
 * Helper namespace for quote block node operations
 *
 * Provides utility functions for working with quote block nodes.
 */
export const QuoteBlockNodeHelpers = {
  /**
   * Check if node is a quote block
   */
  isQuoteBlockNode,

  /**
   * Create a new quote block node with specified content
   *
   * @param content - The quoted text content
   * @returns New quote block node
   *
   * @example
   * ```typescript
   * const quote = QuoteBlockNodeHelpers.createQuoteBlock(
   *   'To be or not to be, that is the question.'
   * );
   * ```
   */
  createQuoteBlock(content: string): QuoteBlockNode {
    const now = new Date();
    const timestamp = now.toISOString();
    return {
      lifecycleStatus: 'active',
      id: `quote-block-${now.getTime()}-${Math.random().toString(36).substring(2, 9)}`,
      nodeType: 'quote-block',
      content,
      createdAt: timestamp,
      modifiedAt: timestamp,
      version: 1,
      properties: {}
    };
  },

  /**
   * Check if quote content is multiline
   *
   * @param node - Quote block node to check
   * @returns True if content contains multiple lines
   *
   * @example
   * ```typescript
   * QuoteBlockNodeHelpers.isMultiline(quoteNode); // true if has newlines
   * ```
   */
  isMultiline(node: QuoteBlockNode): boolean {
    return node.content.includes('\n');
  },

  /**
   * Get the first line of a quote (useful for previews)
   *
   * @param node - Quote block node
   * @returns First line of the quote content
   *
   * @example
   * ```typescript
   * const firstLine = QuoteBlockNodeHelpers.getFirstLine(quoteNode);
   * console.log('Preview:', firstLine);
   * ```
   */
  getFirstLine(node: QuoteBlockNode): string {
    const lines = node.content.split('\n');
    return lines[0] || '';
  },

  /**
   * Get line count for a quote block
   *
   * @param node - Quote block node
   * @returns Number of lines in the quote
   *
   * @example
   * ```typescript
   * const lines = QuoteBlockNodeHelpers.getLineCount(quoteNode);
   * console.log(`Quote has ${lines} lines`);
   * ```
   */
  getLineCount(node: QuoteBlockNode): number {
    if (node.content.length === 0) return 0;
    return node.content.split('\n').length;
  }
};

/** The prefix every line of a quote block's stored content carries. */
export const QUOTE_LINE_PREFIX = '> ';

/**
 * Compute the result of Shift+Enter in a quote block: a newline followed by
 * the `> ` prefix, with the caret after that prefix. A selection is replaced.
 * A caret inside a line's own `>` / `> ` prefix is first moved past it, so the
 * prefix is never split. Content without a prefix on its first line (an empty
 * block, or older content) is left as is; only the new line gains one.
 */
export function insertQuoteLineBreak(
  value: string,
  selectionStart: number,
  selectionEnd: number
): { value: string; caret: number } {
  let start = selectionStart;
  const end = Math.max(selectionEnd, selectionStart);
  if (start === end) {
    const lineStart = start === 0 ? 0 : value.lastIndexOf('\n', start - 1) + 1;
    const match = /^> ?/.exec(value.slice(lineStart));
    if (match && start < lineStart + match[0].length) {
      start = lineStart + match[0].length;
    }
  }
  const insert = `\n${QUOTE_LINE_PREFIX}`;
  return {
    value: value.slice(0, start) + insert + value.slice(Math.max(end, start)),
    caret: start + insert.length
  };
}
