#!/usr/bin/env bun
// Enforces the frontend reactivity rule: an effect only pushes state out to a
// system that is not reactive (the DOM, a timer, a platform or document
// listener, a non-reactive registry). It never derives reactive state from other
// reactive state; that is a `$derived`, an event handler or a method call.
//
// Nothing else stops a new effect from breaking the rule, so every
// `$effect(`, `$effect.pre(` and `$effect.root(` call in the desktop app's
// source is listed in EFFECT_ALLOWLIST: the file, one entry per effect it may
// hold, and the external system that effect drives. The count is per file, so
// an unrelated edit that moves an effect does not break the check.
//
// Fails on:
//   - a file holding more effects than its entry lists (or having no entry):
//     the message names each call site's file and line
//   - an entry whose file holds fewer effects than it lists: a stale entry
//     would otherwise leave room for a new effect to hide in
//
// An effect that writes reactive state is allowlisted only with a `writesState`
// reason, so those stay visible, and their number is capped by
// MAX_STATE_WRITING_EFFECTS: the cap can go down as they are removed and cannot
// go up. The flag covers an assignment in the effect body AND an assignment made
// through a same-file helper function the effect calls. State written through
// an imported module (a store or state class method) or a callback prop is not
// detected: the flag is a hand-kept entry, so that case relies on review.
//
// Scope: the files git lists under `packages/desktop-app/src/` with a scanned
// extension. Test files are out of scope. Comments (line, block and HTML) and
// string literals are blanked before matching, so prose or a string that names
// an effect does not count, as in check-node-type-literals.

import { readFileSync } from "node:fs";
import { join } from "node:path";
import { extensionOf, isTestPath, listRepoFiles, REPO } from "./check-node-type-literals";

export { REPO };

export const SCAN_PREFIX = "packages/desktop-app/src/";
export const SCANNED_EXTENSIONS: ReadonlySet<string> = new Set([".svelte", ".ts", ".js"]);

/** One allowlisted effect: the system it drives, and why it stays if it writes reactive state. */
export interface AllowedEffect {
  /** The external system the effect pushes to. */
  drives: string;
  /** Present when the effect assigns reactive state in its own body: why it stays. */
  writesState?: string;
}

export interface AllowlistEntry {
  file: string;
  /** One element per effect the file may hold, in source order. */
  effects: readonly AllowedEffect[];
}

/** The ceiling on effects that write reactive state. Lower it as they are removed; never raise it. */
export const MAX_STATE_WRITING_EFFECTS = 6;

/** Every state-writing effect that stays says why it needs a design decision rather than a derived value or a handler. */
const writes = (what: string, why: string): string => `writes reactive state (${what}); stays: ${why}`;
const writesVia = (helper: string, what: string, why: string): string =>
  `writes reactive state through ${helper} (${what}); stays: ${why}`;
const PIN = "the shared node store's reachability pin registry (plain maps and eviction timers), released on cleanup";

const L = "packages/desktop-app/src/lib/";

export const EFFECT_ALLOWLIST: readonly AllowlistEntry[] = [
  {
    file: `${L}components/chat/chat-markdown.svelte`,
    effects: [
      { drives: "DOM: patches the rendered markdown into the container element" },
      { drives: "mounted Svelte components: unmounts the ones mounted into the rendered HTML on teardown" },
    ],
  },
  { file: `${L}components/chat/node-card-inline.svelte`, effects: [{ drives: PIN }] },
  {
    file: `${L}components/comments/comments-connector.svelte`,
    effects: [
      { drives: "DOM: draws the comments bracket and its connector lines, redrawn on scroll, resize and DOM changes through listeners and observers removed on cleanup, and scrolls the panel to line a node's comments up with it" },
    ],
  },
  {
    file: `${L}components/chat/remote-tool-confirmation-card.svelte`,
    effects: [
      { drives: "Web Crypto digest of the confirmation text, awaited before it is trusted", writesState: writes("intact", "the async digest result has no handler to hang off; deriving it needs a decision on a derived promise or an await block") },
      { drives: "timer: enables the choices after a delay, cleared on cleanup", writesState: writes("armed", "the arming delay is a timer whose firing is the state change; replacing it needs a decision on how the card is armed") },
      { drives: "DOM: focuses the deny button once the choices are enabled" },
    ],
  },
  {
    file: `${L}components/conflict-toast.svelte`,
    effects: [{ drives: "timers: auto-dismiss timeouts kept in a plain map, cleared for toasts that are gone" }],
  },
  {
    file: `${L}components/layout/app-shell.svelte`,
    effects: [{ drives: "Tauri backend IPC: loads the conflict journal and the seed updates once the database is active" }],
  },
  {
    file: `${L}components/layout/navigation-sidebar.svelte`,
    effects: [{ drives: "document listener: a capture-phase click handler that closes the sub-panel, removed on cleanup" }],
  },
  {
    file: `${L}components/layout/pane-content.svelte`,
    effects: [
      {
        drives:
          "plugin registry dynamic import and daemon node fetch (loadViewerForNodeType, hydrateNode); the import writes the pane's viewer maps when it settles",
        writesState: writesVia("loadViewerForNodeType", "viewerLoading, set before its first await; viewerComponents and viewerLoadErrors when it settles", "the load follows the pane's node type, which a parent changes with no handler to hang it off; needs a decision on where viewers load"),
      },
    ],
  },
  {
    file: `${L}components/onboarding/onboarding-wizard.svelte`,
    effects: [{ drives: "DOM: moves focus to the wizard's primary button when the step changes" }],
  },
  {
    file: `${L}components/query/kanban-view.svelte`,
    effects: [{ drives: "none (reactive state only)", writesState: writes("moveMenuFor, revealedIds", "reseeded per grouping choice and result set; needs a decision on keying that state to them") }],
  },
  { file: `${L}components/query/table-row.svelte`, effects: [{ drives: PIN }] },
  {
    file: `${L}components/references/node-ref-preview.svelte`,
    effects: [{ drives: "DOM: measures the anchor, card and viewport, and writes the card element's position and placed class" }],
  },
  {
    file: `${L}components/relationships/relationship-field.svelte`,
    effects: [{ drives: "timer: clears the search debounce timeout on cleanup" }],
  },
  {
    file: `${L}components/relationships/relationship-viewer-modal.svelte`,
    effects: [
      {
        drives: "daemon fetch of the relationships view (load); the call also resets the modal's transient state",
        writesState: writesVia("resetTransient and load", "edgeDrafts, chosenKey, expandedRows, add* fields, mutationError, phase, view, errorMessage", "load and reset follow the bound open prop, which a parent can set with no handler to hang them off; needs a decision on how the modal is opened"),
      },
    ],
  },
  {
    file: `${L}components/schema/typed-form-shell.svelte`,
    effects: [
      { drives: "daemon fetch of the node's relationships (relationships.load)" },
      { drives: "relationship-changed listener, unsubscribed and its scheduled reload cancelled on cleanup" },
      { drives: "timer and DOM: focuses the first form control after the collapsible opens" },
    ],
  },
  {
    file: `${L}components/settings/import-options-modal.svelte`,
    effects: [
      {
        drives: "import progress listener, unsubscribed when the modal closes; opening it also resets the modal's state (resetToDefaults)",
        writesState: writesVia("resetToDefaults", "modalState, phase, progress, result, errorMessage", "reset and listener follow the bound open prop, which a parent can set with no handler to hang them off; needs a decision on how the modal is opened"),
      },
    ],
  },
  { file: `${L}components/settings/sections/identity-card.svelte`, effects: [{ drives: PIN }] },
  {
    file: `${L}components/viewers/ai-chat-acp-node-viewer.svelte`,
    effects: [
      { drives: "DOM: releases focus to the document when the permission card goes away" },
      { drives: "DOM: scrolls the message list to the bottom" },
    ],
  },
  {
    file: `${L}components/viewers/ai-chat-acp-live-viewer.svelte`,
    effects: [
      { drives: "daemon: follows the chat's ACP session state stream, and stops following it on close" },
    ],
  },
  {
    file: `${L}components/viewers/ai-chat-pty-session.svelte`,
    effects: [
      { drives: "daemon fetch of the nodes an ended session wrote, and a relationship-changed listener, unsubscribed on cleanup" },
    ],
  },
  { file: `${L}components/viewers/ai-chat-header.svelte`, effects: [{ drives: "DOM: focuses and selects the title input while editing" }] },
  {
    file: `${L}components/viewers/ai-chat-native-node-viewer.svelte`,
    effects: [{ drives: "DOM: scrolls the message list to the bottom" }],
  },
  { file: `${L}components/viewers/query-node-viewer.svelte`, effects: [{ drives: PIN }] },
  {
    file: `${L}design/components/code-block-extras.svelte`,
    effects: [
      { drives: "DOM: sets the mermaid preview container's innerHTML" },
      { drives: "async render subsystem (CodeBlockRenderer: syntax highlighting, mermaid), which keeps the result in its own state" },
      { drives: "async render subsystem and its debounce timer: renders or clears the mermaid preview while editing" },
      { drives: "document listener: a click handler that closes the language dropdown, removed on cleanup" },
    ],
  },
  {
    file: `${L}design/components/code-block-view.svelte`,
    effects: [{ drives: "DOM: sets the mermaid diagram container's innerHTML" }],
  },
  { file: `${L}design/components/node-ref-inline.svelte`, effects: [{ drives: PIN }] },
  {
    file: `${L}design/components/table-extras.svelte`,
    effects: [{ drives: "DOM: sets the editing textarea's height to the table view's height" }],
  },
  {
    file: `${L}design/components/textarea-controller.svelte.ts`,
    effects: [
      { drives: "DOM: creates the textarea controller (a plain, non-reactive variable) and shows the node in the element when it appears, and destroys it when the element goes away or the component unmounts" },
      { drives: "DOM: tells the textarea controller the node's type when it changes while the textarea stays mounted" },
      { drives: "DOM: pushes store content into the textarea while its node is not in an edit session in its pane" },
    ],
  },
];

export interface EffectCall {
  file: string;
  line: number;
  /** The call as written, e.g. `$effect.pre(`. */
  call: string;
}

const EFFECT_CALL = /(?<![\w$.])\$effect(?:\.(?:pre|root))?[ \t]*\(/g;

/**
 * The text with comments and string literals blanked to spaces (newlines are
 * kept so line numbers hold). A quote that never closes ends at the line's
 * end, so a stray apostrophe in Svelte markup text blanks one line, not the
 * rest of the file.
 */
export function blankNonCode(file: string, text: string): string {
  const html = file.endsWith(".svelte");
  let out = "";
  let i = 0;
  const blank = (s: string) => s.replace(/[^\n]/g, " ");
  while (i < text.length) {
    const two = text.slice(i, i + 2);
    if (two === "//") {
      const end = text.indexOf("\n", i);
      const stop = end === -1 ? text.length : end;
      out += blank(text.slice(i, stop));
      i = stop;
    } else if (two === "/*") {
      const end = text.indexOf("*/", i + 2);
      const stop = end === -1 ? text.length : end + 2;
      out += blank(text.slice(i, stop));
      i = stop;
    } else if (html && text.startsWith("<!--", i)) {
      const end = text.indexOf("-->", i + 4);
      const stop = end === -1 ? text.length : end + 3;
      out += blank(text.slice(i, stop));
      i = stop;
    } else if (text[i] === '"' || text[i] === "'" || text[i] === "`") {
      const quote = text[i];
      let j = i + 1;
      while (j < text.length) {
        if (text[j] === "\\") {
          j += 2;
          continue;
        }
        if (text[j] === quote) break;
        if (text[j] === "\n" && quote !== "`") break;
        j++;
      }
      const stop = Math.min(j + (text[j] === quote ? 1 : 0), text.length);
      out += blank(text.slice(i, stop));
      i = stop;
    } else {
      out += text[i];
      i++;
    }
  }
  return out;
}

/** Every effect call in one file's text, doc comments and strings excluded. */
export function findEffects(file: string, text: string): EffectCall[] {
  const code = blankNonCode(file, text);
  const calls: EffectCall[] = [];
  for (const match of code.matchAll(EFFECT_CALL)) {
    const line = code.slice(0, match.index).split("\n").length;
    calls.push({ file, line, call: match[0].replace(/\s+/g, "") });
  }
  return calls;
}

/** Whether a repo-relative path is scanned. */
export function isScanned(path: string): boolean {
  if (!path.startsWith(SCAN_PREFIX)) return false;
  if (isTestPath(path)) return false;
  return SCANNED_EXTENSIONS.has(extensionOf(path));
}

/** Repo-relative paths in scope. Throws outside a git checkout. */
export function listScannedFiles(repoRoot: string = REPO): string[] {
  return listRepoFiles(repoRoot, "check-effect-allowlist").filter(isScanned);
}

/** Every effect call over the given files. A file that can't be read is skipped. */
export function scan(files: readonly string[], repoRoot: string = REPO): EffectCall[] {
  const calls: EffectCall[] = [];
  for (const file of files) {
    let text: string;
    try {
      text = readFileSync(join(repoRoot, file), "utf8");
    } catch {
      continue;
    }
    calls.push(...findEffects(file, text));
  }
  return calls;
}

export type Problem =
  | { kind: "uncovered"; file: string; allowed: number; calls: EffectCall[] }
  | { kind: "stale"; file: string; allowed: number; found: number }
  | { kind: "allowlist"; message: string };

/** Problems with the allowlist itself, independent of the source. */
export function allowlistProblems(allowlist: readonly AllowlistEntry[] = EFFECT_ALLOWLIST): Problem[] {
  const problems: Problem[] = [];
  const seen = new Set<string>();
  let stateWriting = 0;
  for (const entry of allowlist) {
    if (seen.has(entry.file)) problems.push({ kind: "allowlist", message: `${entry.file} has more than one allowlist entry; merge them` });
    seen.add(entry.file);
    if (entry.effects.length === 0) problems.push({ kind: "allowlist", message: `${entry.file} lists no effects; delete the entry` });
    for (const effect of entry.effects) {
      if (effect.drives.trim() === "") problems.push({ kind: "allowlist", message: `${entry.file} lists an effect with no external system` });
      if (effect.writesState !== undefined) {
        stateWriting++;
        if (effect.writesState.trim() === "") problems.push({ kind: "allowlist", message: `${entry.file} lists a state-writing effect with no reason` });
      }
    }
  }
  if (stateWriting > MAX_STATE_WRITING_EFFECTS) {
    problems.push({
      kind: "allowlist",
      message: `${stateWriting} allowlisted effects write reactive state, over the cap of ${MAX_STATE_WRITING_EFFECTS}; remove one instead of listing it`,
    });
  }
  return problems;
}

/** Compares the effects found with the allowlist, file by file. */
export function compare(calls: readonly EffectCall[], allowlist: readonly AllowlistEntry[] = EFFECT_ALLOWLIST): Problem[] {
  const byFile = new Map<string, EffectCall[]>();
  for (const call of calls) byFile.set(call.file, [...(byFile.get(call.file) ?? []), call]);
  const allowed = new Map(allowlist.map((entry) => [entry.file, entry.effects.length]));
  const problems: Problem[] = [];
  for (const [file, found] of byFile) {
    const limit = allowed.get(file) ?? 0;
    if (found.length > limit) problems.push({ kind: "uncovered", file, allowed: limit, calls: found });
  }
  for (const [file, limit] of allowed) {
    const found = byFile.get(file)?.length ?? 0;
    if (found < limit) problems.push({ kind: "stale", file, allowed: limit, found });
  }
  return problems;
}

/** The failure message for a set of problems, or null when there are none. */
export function failureMessage(problems: readonly Problem[]): string | null {
  if (problems.length === 0) return null;
  const lines: string[] = [];
  for (const problem of problems) {
    if (problem.kind === "uncovered") {
      lines.push(`  ${problem.file}: ${problem.calls.length} effect${problem.calls.length === 1 ? "" : "s"}, the allowlist covers ${problem.allowed}`);
      for (const call of problem.calls) lines.push(`    ${call.file}:${call.line}: ${call.call}`);
    } else if (problem.kind === "stale") {
      lines.push(`  ${problem.file}: the allowlist lists ${problem.allowed} effect${problem.allowed === 1 ? "" : "s"}, the file has ${problem.found} (stale entry)`);
    } else {
      lines.push(`  ${problem.message}`);
    }
  }
  return [
    `${problems.length} problem${problems.length === 1 ? "" : "s"} with effects outside the reviewed allowlist (scripts/check-effect-allowlist.ts):`,
    ...lines,
    "",
    "An effect only pushes state out to a system that is not reactive (the DOM, a timer, a platform listener). To derive state use $derived,",
    "to react to an action use an event handler or a method. If this effect really drives an external system, add or adjust the file's",
    "EFFECT_ALLOWLIST entry with that system named. A stale entry is deleted or its count lowered.",
  ].join("\n");
}

/** Every problem over the given files and allowlist. */
export function check(files: readonly string[], repoRoot: string = REPO, allowlist: readonly AllowlistEntry[] = EFFECT_ALLOWLIST): Problem[] {
  return [...allowlistProblems(allowlist), ...compare(scan(files, repoRoot), allowlist)];
}

if (import.meta.main) {
  const message = failureMessage(check(listScannedFiles()));
  if (message) {
    console.error(message);
    process.exit(1);
  }
  console.log("✓ Every effect is covered by the allowlist.");
}
