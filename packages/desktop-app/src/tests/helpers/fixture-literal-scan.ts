/**
 * Counts full literals of core types in a source text. Used by the ratchet in
 * `design/fixture-literal-ceiling.test.ts`, which says what a full literal is.
 */

export type LiteralKind = 'node' | 'task' | 'schemaNode' | 'schemaField' | 'chat';

const ENVELOPE = ['id', 'nodeType', 'content', 'version', 'createdAt', 'modifiedAt'];
const SCHEMA_FIELD = ['name', 'friendlyName', 'type', 'protection', 'indexed'];

function hasAll(keys: Set<string>, wanted: string[]): boolean {
  return wanted.every((k) => keys.has(k));
}

/** The core type an object literal with these own keys is a full literal of, if any. */
export function classifyKeys(keys: Set<string>): LiteralKind | null {
  if (hasAll(keys, ENVELOPE)) {
    if (keys.has('isCore')) return 'schemaNode';
    if (keys.has('agent') || keys.has('provider') || keys.has('turnStatus')) return 'chat';
    if (keys.has('status')) return 'task';
    return 'node';
  }
  if (hasAll(keys, SCHEMA_FIELD)) return 'schemaField';
  return null;
}

const IDENT_START = /[A-Za-z_$]/;
const IDENT_PART = /[A-Za-z0-9_$]/;

/** Count the full literals in one source text, by kind. */
export function countLiterals(source: string): Record<LiteralKind, number> {
  const counts: Record<LiteralKind, number> = {
    node: 0,
    task: 0,
    schemaNode: 0,
    schemaField: 0,
    chat: 0
  };
  const stack: Set<string>[] = [];
  // True right after `{` or `,` inside an object, where a key may start.
  let entryStart = false;
  let i = 0;
  const n = source.length;

  const closeObject = () => {
    const keys = stack.pop();
    if (!keys) return;
    const kind = classifyKeys(keys);
    if (kind) counts[kind]++;
  };

  while (i < n) {
    const c = source[i];
    const next = source[i + 1];
    if (c === '/' && next === '/') {
      while (i < n && source[i] !== '\n') i++;
      continue;
    }
    if (c === '/' && next === '*') {
      const end = source.indexOf('*/', i + 2);
      i = end === -1 ? n : end + 2;
      continue;
    }
    if (c === "'" || c === '"' || c === '`') {
      const start = i;
      i++;
      while (i < n && source[i] !== c) {
        if (source[i] === '\\') i++;
        i++;
      }
      i++;
      // A quoted key: `'nodeType': value`.
      if (entryStart && stack.length > 0 && c !== '`') {
        let j = i;
        while (j < n && /\s/.test(source[j])) j++;
        if (source[j] === ':') stack[stack.length - 1].add(source.slice(start + 1, i - 1));
      }
      entryStart = false;
      continue;
    }
    if (c === '{') {
      stack.push(new Set());
      entryStart = true;
      i++;
      continue;
    }
    if (c === '}') {
      closeObject();
      entryStart = false;
      i++;
      continue;
    }
    if (c === ',') {
      entryStart = stack.length > 0;
      i++;
      continue;
    }
    if (/\s/.test(c)) {
      i++;
      continue;
    }
    if (entryStart && IDENT_START.test(c)) {
      let j = i;
      while (j < n && IDENT_PART.test(source[j])) j++;
      const name = source.slice(i, j);
      let k = j;
      while (k < n && /\s/.test(source[k])) k++;
      const after = source[k];
      // `name: value`, or shorthand `name,` / `name }`.
      if (after === ':' || after === ',' || after === '}') stack[stack.length - 1].add(name);
      entryStart = false;
      i = j;
      continue;
    }
    entryStart = false;
    i++;
  }
  return counts;
}
