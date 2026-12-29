/**
 * A row stand-in with reactive content, for tests that type into a code block: a code
 * block's state reads only the row's id and content.
 */

export function createReactiveRow(id: string, content: string): { id: string; content: string } {
  const row = $state({ id, content });
  return row;
}
