/**
 * Guards SharedNodeStore's opt-in eviction-reachability invariant by construction.
 *
 * SharedNodeStore evicts a cached node once it is unreachable through BOTH of its
 * reachability channels: the `structureTree` walk (automatic — a node is safe as
 * long as it's a descendant of an open tab's document root) and the `pinNodes`/
 * `unpinAll` API (opt-in — a component displaying a node OUTSIDE that structural
 * relationship, e.g. a query-view row, a `[[wikilink]]` reference, or a node-card,
 * must pin it explicitly for as long as it's displayed).
 *
 * The pin channel is unenforced: nothing stops a new component from reading
 * `sharedNodeStore.getNode`/`ensureNode` on a node outside the structureTree walk
 * without also pinning it, silently reintroducing the "node vanishes/shows as
 * deleted while still on screen" bug three separate historical instances of this
 * exact mistake were fixed for (a query-view row, a wikilink reference, and a
 * node-card reference — each caught only by manual review, not by any automated
 * signal). This test is that automated signal.
 *
 * ## Mechanism
 *
 * Every non-test `.ts`/`.svelte` file under `src/` that calls `getNode`/
 * `ensureNode` on the store (either via the `sharedNodeStore` singleton import or
 * the `SharedNodeStore.getInstance()` form) must satisfy one of:
 *
 *   1. It also calls `pinReachableNodes(...)` or `...pinNodes(...)` in the SAME
 *      file — the normal shape for a component instance that reads a per-instance
 *      dynamic id it doesn't structurally own (TableRow, NodeRefInline,
 *      QueryNodeViewer, NodeCardInline, node-ref-preview.svelte.ts all follow
 *      this). This is the shape a new consumer of the bug class is expected to
 *      hit, and the one this guard is primarily written to catch.
 *   2. It is `reactive-node-service.svelte.ts` — the one call site the original
 *      eviction design explicitly carves out: it only ever reads structureTree-
 *      adjacent nodes within its own open document.
 *   3. It is listed in `REACHABLE_WITHOUT_PIN` below, with a reason. Every entry
 *      here was manually audited (see the commit that introduced `pinNodes`) as
 *      reading a node that either IS the open tab's own root/property-panel
 *      target, or receives an id that a parent component already pinned as part
 *      of the same result set (ListView/KanbanView read ids QueryNodeViewer
 *      already pinned wholesale). Adding a new entry here is a real, reviewable
 *      claim that a new call site is safe for one of those same reasons — it is
 *      not a silent opt-out.
 *
 * A file calling `getNode`/`ensureNode` that matches none of the three is a
 * violation: either a genuinely new instance of the bug, or a legitimately safe
 * new consumer that hasn't justified itself in `REACHABLE_WITHOUT_PIN` yet.
 */

import { describe, it, expect } from 'bun:test';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// DOM-free source scan: it reads files and matches text, so it runs under
// `bun test scripts/` with the other tooling checks, not in the Happy-DOM run.
const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const srcRoot = path.join(repoRoot, 'packages/desktop-app/src');

/** The one call site the eviction design itself exempts — see the module doc. */
const REACTIVE_NODE_SERVICE = 'lib/services/reactive-node-service.svelte.ts';

/** The store's own implementation — defines getNode/ensureNode, doesn't call them. */
const STORE_IMPLEMENTATION = 'lib/services/shared-node-store.svelte.ts';

/**
 * Files that read `getNode`/`ensureNode` without a same-file pin, each with the
 * structural reason an audit found it safe. See the module doc for what each
 * reason means and why it doesn't need a same-file pin call.
 */
const REACHABLE_WITHOUT_PIN: Record<string, string> = {
  'lib/services/mention-node-service.ts':
    'Caches the node it just created; its id becomes the root of the tab base-node.svelte opens for it immediately after, which is the open-tab root the eviction design carves out.',
  'lib/design/components/base-node-viewer.svelte':
    'Reads the viewer\'s own nodeId and its structureTree children/descendants — the document tree it renders.',
  'lib/design/components/row-node-read.ts':
    "Reads a row's own node by id (readRowNode) and the types of its children (outlineChildIds) — a structureTree member of the document the row is rendered in, or the viewer's blank placeholder, which is not stored.",
  'lib/design/components/schema-field-update.ts':
    'Writes a field on the node the calling property-form is already displaying (itself structureTree-reachable or the open tab root).',
  'lib/components/comments/comments-panel.svelte':
    "Reads the text of the node the viewer's Comments panel is open on, for the composer's placeholder: the viewer's own root or one of its rendered rows, so the open tab root or a structureTree member of the document it sits beside.",
  'lib/components/schema/generic-schema-form.svelte':
    "Property panel for the currently-open node's own nodeId.",
  'lib/components/schema/typed-form-shell.svelte':
    "Watches the property panel's own nodeId to time its relationships load — the open tab's node, same as the forms it wraps.",
  'lib/components/property-forms/task-schema-form.svelte':
    "Property panel for the currently-open node's own nodeId.",
  'lib/components/property-forms/person-schema-form.svelte':
    "Property panel for the currently-open node's own nodeId.",
  'lib/components/layout/pane-content.svelte':
    'Resolves the pane\'s own tab content nodeId — about to become (or already is) an open tab root.',
  'lib/components/layout/tab-system.svelte':
    "Reads each open tab's own content nodeId to compute its title.",
  'lib/components/viewers/ai-chat-native-node-viewer.svelte':
    "Reads the viewer's own nodeId — the open tab root.",
  'lib/components/viewers/ai-chat-acp-node-viewer.svelte':
    "Reads the viewer's own nodeId — the open tab root, same as ai-chat-native-node-viewer.svelte.",
  'lib/components/viewers/ai-chat-acp-live-viewer.svelte':
    "Reads the session id of its own nodeId — the open tab root it wraps ai-chat-acp-node-viewer.svelte for.",
  'lib/components/viewers/ai-chat-header.svelte':
    "Reads the title of its viewer's own nodeId, same as the chat viewers that host it.",
  'lib/components/viewers/ai-chat-pty-session.svelte':
    "Reads the viewer's own nodeId, same as ai-chat-native-node-viewer.svelte.",
  'lib/components/viewers/play-node-viewer.svelte':
    "Reads the viewer's own nodeId — the open tab root.",
  'lib/services/navigation-service.ts':
    'Resolves a navigation target synchronously to open a tab with it — a one-time read, not a live display binding; once opened the node is a tab root.',
  'lib/components/query/list-view.svelte':
    "Reads ids from its `nodeIds` prop — the exact set QueryNodeViewer already pinned wholesale before passing it down.",
  'lib/components/query/kanban-view.svelte':
    'Reads ids from its `nodeIds` prop, same as list-view.svelte.',
  'lib/extension-api/index.ts':
    "The host API's `nodes.getNode`, a pass-through read for extensions. It neither fetches nor pins, and its doc says a node outside every open document can be evicted while it is shown.",
};

/** Every .ts and .svelte file under src/, recursively, excluding tests. */
function sourceFiles(dir: string): string[] {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (full.split(path.sep).includes('tests')) return [];
      return sourceFiles(full);
    }
    return /\.(ts|svelte)$/.test(entry.name) ? [full] : [];
  });
}

/**
 * Drops full-line comments (`// ...`) and jsdoc/block-comment continuation lines
 * (`* ...`) before matching, so a doc example mentioning `sharedNodeStore.getNode(`
 * in prose isn't mistaken for a real call site. Not a full comment parser — good
 * enough for this codebase's comment shapes, matching node-accent-colors.test.ts's
 * precedent of a targeted regex over a full AST parse.
 *
 * Known gap: a TRAILING comment on a code line (`const x = 1; // pinNodes(...)`)
 * is not stripped, so in principle a comment could satisfy PIN_CALL and mask a
 * real unpinned read on the same line. No file in this codebase does that today
 * (grep for a trailing `//` after a `getNode`/`ensureNode`/`pinNodes` call finds
 * none), but a reviewer adding a new call site should know a same-line trailing
 * comment isn't a substitute for this check actually seeing a real pin call.
 */
function stripCommentLines(source: string): string {
  return source
    .split('\n')
    .filter((line) => {
      const trimmed = line.trim();
      return !trimmed.startsWith('*') && !trimmed.startsWith('//');
    })
    .join('\n');
}

/** `sharedNodeStore.getNode(`/`.ensureNode(`, or the equivalent `SharedNodeStore.getInstance()` form. */
const READ_CALL = /(sharedNodeStore|SharedNodeStore\s*\.\s*getInstance\s*\(\s*\))\s*\.\s*(getNode|ensureNode)\s*\(/;

/** `pinReachableNodes(...)`, or a direct `sharedNodeStore.pinNodes(...)`/`SharedNodeStore.getInstance().pinNodes(...)` call. */
const PIN_CALL =
  /(pinReachableNodes\s*\(|(sharedNodeStore|SharedNodeStore\s*\.\s*getInstance\s*\(\s*\))\s*\.\s*pinNodes\s*\()/;

describe('SharedNodeStore pin-reachability guard', () => {
  it('never reads a node from SharedNodeStore without an in-file pin or a documented reachability exemption', () => {
    const offenders = sourceFiles(srcRoot)
      .map((file) => path.relative(srcRoot, file))
      .filter((rel) => rel !== REACTIVE_NODE_SERVICE && rel !== STORE_IMPLEMENTATION)
      .filter((rel) => {
        const code = stripCommentLines(fs.readFileSync(path.join(srcRoot, rel), 'utf8'));
        return READ_CALL.test(code) && !PIN_CALL.test(code);
      })
      .filter((rel) => !(rel in REACHABLE_WITHOUT_PIN))
      .sort();

    if (offenders.length > 0) {
      throw new Error(
        `${offenders.join(', ')} read a SharedNodeStore node without pinning it and without a documented ` +
          `REACHABLE_WITHOUT_PIN exemption in this test file. A node this displays outside its own document's ` +
          `structureTree can be silently evicted while still on screen. Either pin the id(s) it reads with ` +
          `pinReachableNodes(ownerId, ids) (see pin-node-reachability.ts), or — only if it genuinely reads its ` +
          `own tab's node or an id a parent already pinned — add it to REACHABLE_WITHOUT_PIN with the reason.`
      );
    }
    expect(offenders).toEqual([]);
  });
});
