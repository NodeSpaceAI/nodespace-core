/**
 * Type-Safe OrderedList Node Wrapper
 *
 * Provides ergonomic, type-safe access to ordered list node properties
 * while maintaining the universal Node storage model.
 *
 * @example
 * ```typescript
 * import { Node } from '$lib/types/node';
 * import { OrderedListNode, isOrderedListNode } from '$lib/types/ordered-list-node';
 *
 * // Type guard
 * if (isOrderedListNode(node)) {
 *   console.log('This is an ordered list item');
 * }
 * ```
 */

import type { Node, NodeEnvelope } from './node';
import { isExactly } from './core-node-types';

/**
 * OrderedList node interface extending base Node
 *
 * Represents an item in an ordered (numbered) list.
 */
export interface OrderedListNode extends NodeEnvelope {
  nodeType: 'ordered-list';
}

/**
 * Type guard to check if a node is an ordered list node
 *
 * @param node - Node to check
 * @returns True if node is an ordered list node
 *
 * @example
 * ```typescript
 * if (isOrderedListNode(node)) {
 *   // TypeScript knows node is OrderedListNode here
 *   console.log('List item:', node.content);
 * }
 * ```
 */
export function isOrderedListNode(node: Node): node is OrderedListNode {
  return isExactly(node.nodeType, 'ordered-list');
}

/**
 * Helper namespace for ordered list node operations
 *
 * Provides utility functions for working with ordered list nodes.
 */
export const OrderedListNodeHelpers = {
  /**
   * Check if node is an ordered list
   */
  isOrderedListNode,

  /**
   * Create a new ordered list node with specified content
   *
   * @param content - The list item content
   * @returns New ordered list node
   *
   * @example
   * ```typescript
   * const item = OrderedListNodeHelpers.createOrderedListItem(
   *   'First step in the process'
   * );
   * ```
   */
  createOrderedListItem(content: string): OrderedListNode {
    const now = new Date();
    const timestamp = now.toISOString();
    return {
      lifecycleStatus: 'active',
      id: `ordered-list-${now.getTime()}-${Math.random().toString(36).substring(2, 9)}`,
      nodeType: 'ordered-list',
      content,
      createdAt: timestamp,
      modifiedAt: timestamp,
      version: 1,
      properties: {}
    };
  },

  /**
   * Check if list item content is multiline
   *
   * @param node - Ordered list node to check
   * @returns True if content contains multiple lines
   *
   * @example
   * ```typescript
   * OrderedListNodeHelpers.isMultiline(listNode); // true if has newlines
   * ```
   */
  isMultiline(node: OrderedListNode): boolean {
    return node.content.includes('\n');
  },

  /**
   * Get the first line of a list item (useful for previews)
   *
   * @param node - Ordered list node
   * @returns First line of the list item content
   *
   * @example
   * ```typescript
   * const firstLine = OrderedListNodeHelpers.getFirstLine(listNode);
   * console.log('Preview:', firstLine);
   * ```
   */
  getFirstLine(node: OrderedListNode): string {
    const lines = node.content.split('\n');
    return lines[0] || '';
  },

  /**
   * Get line count for an ordered list item
   *
   * @param node - Ordered list node
   * @returns Number of lines in the list item
   *
   * @example
   * ```typescript
   * const lines = OrderedListNodeHelpers.getLineCount(listNode);
   * console.log(`List item has ${lines} lines`);
   * ```
   */
  getLineCount(node: OrderedListNode): number {
    if (node.content.length === 0) return 0;
    return node.content.split('\n').length;
  },

  /**
   * Extract leading number from content if present
   *
   * @param content - List item content
   * @returns Extracted number or null if not found
   *
   * @example
   * ```typescript
   * OrderedListNodeHelpers.extractNumber('1. First item'); // 1
   * OrderedListNodeHelpers.extractNumber('42. Answer'); // 42
   * OrderedListNodeHelpers.extractNumber('No number here'); // null
   * ```
   */
  extractNumber(content: string): number | null {
    const match = content.match(/^(\d+)\.\s/);
    return match ? parseInt(match[1], 10) : null;
  },

  /**
   * Check if content starts with a number prefix
   *
   * @param node - Ordered list node
   * @returns True if content starts with "N. "
   *
   * @example
   * ```typescript
   * OrderedListNodeHelpers.hasNumberPrefix(listNode); // true if starts with "1. "
   * ```
   */
  hasNumberPrefix(node: OrderedListNode): boolean {
    return /^\d+\.\s/.test(node.content);
  },

  /**
   * Remove number prefix from content if present
   *
   * @param content - List item content
   * @returns Content without number prefix
   *
   * @example
   * ```typescript
   * OrderedListNodeHelpers.removeNumberPrefix('1. First item'); // "First item"
   * OrderedListNodeHelpers.removeNumberPrefix('No prefix'); // "No prefix"
   * ```
   */
  removeNumberPrefix(content: string): string {
    return content.replace(/^\d+\.\s/, '');
  }
};

/**
 * The number and dot an ordered-list line starts with, as stored: `2. second`,
 * `10.tenth`. The app shows lines numbered by position, so this mark is replaced
 * on display whatever number it holds. A dot followed by a digit is a decimal in
 * the line's text (`3.5 cups`), not a mark.
 */
export const ORDERED_LIST_LINE_NUMBER = /^(\d+)\.(?!\d)\s?/;

/**
 * A line left with a bare `1` after its dot was deleted (`1Item`, `1 Item`, `1`),
 * read as the number 1. A line starting with any other number and no dot is the
 * line's own text.
 */
const BARE_ONE = /^1(?![\d.])\s?/;

/**
 * The content of an ordered-list node as stored: each line keeps the number it was
 * written with (`2. second` stays `2. second`, `10. tenth` stays `10. tenth`), and a
 * line with no number gets the one after the line above it. A list written
 * `1. 2. 3.` and one written `1. 1. 1.` are both stored as written.
 */
export function numberOrderedListLines(content: string): string {
  let previous = 0;
  return content
    .split('\n')
    .map((line) => {
      const numbered = ORDERED_LIST_LINE_NUMBER.exec(line);
      if (numbered) {
        previous = Number(numbered[1]);
        return `${numbered[1]}. ${line.slice(numbered[0].length)}`;
      }
      const bareOne = BARE_ONE.exec(line);
      if (bareOne) {
        previous = 1;
        return `1. ${line.slice(bareOne[0].length)}`;
      }
      previous += 1;
      return `${previous}. ${line.trim() === '' ? '' : line}`;
    })
    .join('\n');
}

/**
 * The lines of an ordered-list node as the app shows them: each stored number is
 * replaced by the line's position, so a stored `1. 1. 1.` and `1. 2. 3.` both show
 * as 1, 2, 3. `packages/core/src/utils/displayed_text.rs` derives the same text,
 * which comment ranges are anchored to.
 */
export function orderedListDisplayLines(content: string): string {
  return content
    .split('\n')
    .map((line, index) => `${index + 1}. ${line.replace(ORDERED_LIST_LINE_NUMBER, '')}`)
    .join('\n');
}

/**
 * Shift+Enter in an ordered list: a newline followed by the next number, with the
 * caret after it. The next number is one more than that of the line the caret is
 * on, as `numberOrderedListLines` reads it. A selection is replaced, and a caret
 * inside a line's own number is moved past it, so the number is never split.
 */
export function insertOrderedListLineBreak(
  value: string,
  selectionStart: number,
  selectionEnd: number
): { value: string; caret: number } {
  let start = selectionStart;
  const end = Math.max(selectionEnd, selectionStart);
  const lineStart = start === 0 ? 0 : value.lastIndexOf('\n', start - 1) + 1;
  const caretLineIndex = value.slice(0, lineStart).split('\n').length - 1;
  const caretLine = numberOrderedListLines(value).split('\n')[caretLineIndex];
  const current = Number(ORDERED_LIST_LINE_NUMBER.exec(caretLine)?.[1]);
  if (start === end) {
    const mark = ORDERED_LIST_LINE_NUMBER.exec(value.slice(lineStart));
    if (mark && start < lineStart + mark[0].length) {
      start = lineStart + mark[0].length;
    }
  }
  const insert = `\n${current + 1}. `;
  return {
    value: value.slice(0, start) + insert + value.slice(Math.max(end, start)),
    caret: start + insert.length
  };
}
