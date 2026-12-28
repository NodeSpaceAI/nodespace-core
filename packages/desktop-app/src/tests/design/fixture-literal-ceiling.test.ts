/**
 * Ratchet on full core-type literals in the frontend test sources.
 *
 * Tests build a Node, a task node, a schema field, a schema node or a seeded AI
 * chat node through the one builder in `helpers/builders.ts`. When a core type
 * changes shape, that builder is the only test code that needs an edit, but only
 * as long as tests do not repeat the whole shape by hand. This scan counts the
 * hand-written full literals of those types outside the builders and fails when
 * a count is higher than the ceiling recorded in `fixture-literal-ceiling.json`.
 *
 * The ceiling only goes down: when a migration removes literals, lower the
 * number in the JSON file in the same change (the failure message says which).
 * Raising it is not the answer to a failure: build the fixture with the builder.
 *
 * A "full literal" is an object literal that writes out the type's whole
 * identifying set of keys itself:
 *   - Node: id, nodeType, content, version, createdAt, modifiedAt
 *   - task node: those, plus status
 *   - schema node: those, plus isCore
 *   - chat node: those, plus agent, provider or turnStatus
 *   - schema field: name, friendlyName, type, protection, indexed
 * An object passed straight to a builder (`buildNode({ ... })`) is not a literal.
 * Each literal is counted once, as its most specific type. A literal that spreads
 * another object (`...x`) still counts when it writes the keys itself.
 */
import { describe, it, expect } from 'vitest';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative, resolve } from 'node:path';
import { countLiterals, type LiteralKind } from '../helpers/fixture-literal-scan';

const TESTS_DIR = resolve(__dirname, '..');
// The builders are where the full shape is allowed to live; this file holds
// sample sources for its own checks.
const EXCLUDED = new Set(['helpers/builders.ts', 'design/fixture-literal-ceiling.test.ts']);

function listSources(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) out.push(...listSources(full));
    else if (/\.(ts|js)$/.test(entry)) out.push(full);
  }
  return out;
}

function scanTests(): {
  total: Record<LiteralKind, number>;
  byFile: Map<string, Record<LiteralKind, number>>;
} {
  const total: Record<LiteralKind, number> = {
    node: 0,
    task: 0,
    schemaNode: 0,
    schemaField: 0,
    chat: 0
  };
  const byFile = new Map<string, Record<LiteralKind, number>>();
  for (const file of listSources(TESTS_DIR)) {
    const rel = relative(TESTS_DIR, file).split('\\').join('/');
    if (EXCLUDED.has(rel)) continue;
    const counts = countLiterals(readFileSync(file, 'utf8'));
    byFile.set(rel, counts);
    for (const kind of Object.keys(total) as LiteralKind[]) total[kind] += counts[kind];
  }
  return { total, byFile };
}

describe('fixture literal ceiling', () => {
  it('counts a full literal of each core type, and only a full one', () => {
    const src = `
      const a = { id: 'a', nodeType: 'text', content: '', version: 1, createdAt: x, modifiedAt: y, properties: {} };
      const b = { id, nodeType: 'task', content, version, createdAt, modifiedAt, status: 'open' };
      const c = { id: 's', nodeType: 'schema', content: 's', version: 1, createdAt: x, modifiedAt: y, isCore: true };
      const d = { id: 'c', nodeType: 'ai-chat-native', content: '', version: 1, createdAt: x, modifiedAt: y, agent: 'a' };
      const e = { name: 'n', friendlyName: 'N', type: 'text', protection: 'user', indexed: false };
      const partial = { id: 'a', nodeType: 'text', content: 'only some keys' };
      const spreadOnly = { ...base, content: 'x' };
      const quoted = { 'name': 'n', 'friendlyName': 'N', 'type': 'text', 'protection': 'user', 'indexed': false };
      // { id: 1, nodeType: 2, content: 3, version: 4, createdAt: 5, modifiedAt: 6 }
      const str = "{ id: 1, nodeType: 2, content: 3, version: 4, createdAt: 5, modifiedAt: 6 }";
    `;
    expect(countLiterals(src)).toEqual({
      node: 1,
      task: 1,
      schemaNode: 1,
      chat: 1,
      schemaField: 2
    });
  });

  it('does not count destructuring patterns, and reads past regexes and template strings', () => {
    const src = `
      const { id, nodeType, content, version, createdAt, modifiedAt } = node;
      ({ id, nodeType, content, version, createdAt, modifiedAt } = other);
      const re = /"/;
      const t = \`\${ { id: 'a', nodeType: 't', content: '', version: 1, createdAt: x, modifiedAt: y } }\`;
      const viaBuilder = buildNode({ id: 'c', nodeType: 't', content: '', version: 1, createdAt: x, modifiedAt: y });
      const after = { id: 'b', nodeType: 't', content: '', version: 1, createdAt: x, modifiedAt: y };
    `;
    expect(countLiterals(src).node).toBe(2);
  });

  it('counts a literal nested in another literal separately', () => {
    const src = `const w = { items: [{ id: 'a', nodeType: 't', content: '', version: 1, createdAt: x, modifiedAt: y }] };`;
    expect(countLiterals(src).node).toBe(1);
  });

  it('finds no more full literals in the test sources than the recorded ceiling', () => {
    const ceiling = JSON.parse(
      readFileSync(join(__dirname, 'fixture-literal-ceiling.json'), 'utf8')
    ) as Record<LiteralKind, number>;
    const { total, byFile } = scanTests();

    // A missing or non-numeric ceiling must fail, not silently skip the check.
    for (const kind of Object.keys(total) as LiteralKind[]) {
      expect(typeof ceiling[kind], `ceiling for ${kind}`).toBe('number');
    }

    const risen = (Object.keys(total) as LiteralKind[]).filter((k) => total[k] > ceiling[k]);
    if (risen.length > 0) {
      const detail = risen
        .map((kind) => {
          const files = [...byFile.entries()]
            .filter(([, c]) => c[kind] > 0)
            .map(([f, c]) => `    ${f}: ${c[kind]}`)
            .join('\n');
          return `  ${kind}: ${total[kind]} found, ceiling ${ceiling[kind]}\n${files}`;
        })
        .join('\n');
      throw new Error(
        `Full literals of a core type were added outside helpers/builders.ts. Build the fixture with the builder (buildNode, buildTaskNode, buildSchemaField, buildSchemaNode, buildChatNode) instead.\n${detail}`
      );
    }

    const fallen = (Object.keys(total) as LiteralKind[]).filter((k) => total[k] < ceiling[k]);
    // Fewer literals than the ceiling is progress: the ceiling must follow it down.
    expect(
      fallen.map(
        (k) =>
          `${k}: ${total[k]} found, ceiling ${ceiling[k]} (lower it in fixture-literal-ceiling.json)`
      )
    ).toEqual([]);
  });
});
