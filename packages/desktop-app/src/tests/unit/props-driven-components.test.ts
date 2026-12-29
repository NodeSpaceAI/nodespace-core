/**
 * Props-Driven Component Tests
 *
 * Verifies that refactored UI components are props-driven and Tauri-independent:
 * - BacklinksPanel: renders the backlinks it is given (no store subscription)
 * - Task rows: the state shown comes from the node's status or the content marker
 * - NavigationSidebar: no @tauri-apps/api/event import
 * - AppShell: reloads schemas and collections on the data-plane-ready event
 *
 * All logic tests run in Happy-DOM mode (`bun run test`).
 */

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup, fireEvent } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import BacklinksPanel from '$lib/design/components/backlinks-panel.svelte';
import type { NodeReference } from '$lib/types/node';
import { deriveTaskState, stripTaskMarker } from '$lib/design/components/task-state-syntax';
import { DATA_PLANE_READY_EVENT } from '$lib/services/daemon-status';
import { taskNodePlugin, issueNodePlugin } from '$lib/plugins/core-plugins';

/** Read a file by its path under packages/desktop-app, resolved from this file so any runner cwd works. */
function readDesktopAppFile(path: string): string {
  return readFileSync(resolve(__dirname, '../../..', path), 'utf8');
}

// ============================================================================
// BacklinksPanel — Props Interface
// ============================================================================

describe('BacklinksPanel props contract', () => {
  afterEach(() => {
    cleanup();
  });

  /** The trigger's text with its line breaks and indentation collapsed. */
  const triggerText = (view: { container: HTMLElement }) =>
    (
      view.container.querySelector('[aria-label="Toggle backlinks panel"]')?.textContent ?? ''
    ).replace(/\s+/g, ' ');

  async function renderOpen(backlinks?: NodeReference[]) {
    const view = render(BacklinksPanel, { props: backlinks ? { backlinks } : {} });
    await fireEvent.click(view.getByLabelText('Toggle backlinks panel'));
    return view;
  }

  it('counts zero nodes and lists nothing when it is given no backlinks', async () => {
    const view = await renderOpen();

    expect(triggerText(view)).toContain('(0 nodes)');
    expect(view.container.querySelectorAll('a')).toHaveLength(0);
  });

  it.each([
    [1, '(1 node)'],
    [2, '(2 nodes)'],
    [5, '(5 nodes)']
  ])('shows the count of %i backlinks as %s', async (count, expected) => {
    const backlinks: NodeReference[] = Array.from({ length: count }, (_, i) => ({
      id: `node-${i}`,
      title: `Note ${i}`,
      nodeType: 'text'
    }));

    const view = await renderOpen(backlinks);

    expect(triggerText(view)).toContain(expected);
  });

  it('lists each backlink by title with a link to its node, in the order given', async () => {
    const view = await renderOpen([
      { id: 'node-1', title: 'First Note', nodeType: 'text' },
      { id: 'node-2', title: 'Second Note', nodeType: 'task' }
    ]);

    const links = Array.from(view.container.querySelectorAll('a'));
    expect(links.map((a) => a.getAttribute('href'))).toEqual([
      'nodespace://node-1',
      'nodespace://node-2'
    ]);
    expect(links.map((a) => a.textContent?.trim())).toEqual(['First Note', 'Second Note']);
  });

  it('falls back to the node id when a backlink has no title', async () => {
    const view = await renderOpen([{ id: 'abc-123', title: null, nodeType: 'text' }]);

    expect(view.container.querySelector('a')?.textContent?.trim()).toBe('abc-123');
  });
});

// ============================================================================
// TaskNode — Props Interface and Task State Logic
// ============================================================================

describe('TaskNode props contract', () => {
  it('derives taskState from metadata.taskState, falling back to content task syntax', () => {
    // metadata.taskState from extractNodeMetadata takes priority
    expect(deriveTaskState({ taskState: 'completed' }, 'Some content')).toBe('completed');
    expect(deriveTaskState({ taskState: 'inProgress' }, 'Some content')).toBe('inProgress');
    expect(deriveTaskState({ taskState: 'pending' }, 'Some content')).toBe('pending');

    // Falls back to content-based detection when metadata has no taskState
    expect(deriveTaskState({}, '- [x] Completed task')).toBe('completed');
    expect(deriveTaskState({}, '[X] Completed task')).toBe('completed');
    expect(deriveTaskState({}, '- [~] Started task')).toBe('inProgress');
    expect(deriveTaskState({}, '[o] Started task')).toBe('inProgress');
    expect(deriveTaskState({}, '- [ ] Open task')).toBe('pending');
    expect(deriveTaskState({}, 'Regular text without task syntax')).toBe('pending');
  });

  it('only reads the in-progress marker from the leading brackets', () => {
    expect(deriveTaskState({}, '[ ] Finish memo]')).toBe('pending');
    expect(deriveTaskState({}, 'Write the memo] draft')).toBe('pending');
    expect(deriveTaskState({}, '[ ] Mark [o] later')).toBe('pending');
  });

  it('strips a leading task marker from content', () => {
    expect(stripTaskMarker('- [x] Done')).toBe('Done');
    expect(stripTaskMarker('[ ] Open')).toBe('Open');
    expect(stripTaskMarker('Plain [o] text')).toBe('Plain [o] text');
  });

  it('maps the status of a task to the state its row shows', () => {
    const extract = taskNodePlugin.extractMetadata!;
    const stateOf = (status?: string) => extract({ nodeType: 'task', status } as never).taskState;

    expect(stateOf('open')).toBe('pending');
    expect(stateOf('OPEN')).toBe('pending');
    expect(stateOf(undefined)).toBe('pending');
    expect(stateOf('in_progress')).toBe('inProgress');
    expect(stateOf('IN_PROGRESS')).toBe('inProgress');
    expect(stateOf('done')).toBe('completed');
    expect(stateOf('DONE')).toBe('completed');
    // A cancelled task is finished work: its row shows completed.
    expect(stateOf('cancelled')).toBe('completed');
    expect(stateOf('CANCELLED')).toBe('completed');
  });

  it('shows an issue in review as in progress and carries its status and priority along', () => {
    const extract = issueNodePlugin.extractMetadata!;

    const metadata = extract({
      nodeType: 'issue',
      status: 'in_review',
      priority: 'high',
      properties: { custom: 'kept' }
    } as never);

    expect(metadata).toMatchObject({
      taskState: 'inProgress',
      status: 'in_review',
      priority: 'high',
      custom: 'kept'
    });
  });
});

// ============================================================================
// NavigationSidebar — No Tauri imports
// ============================================================================

describe('NavigationSidebar Tauri independence', () => {
  it('does not import the Tauri event API', () => {
    const sidebar = readDesktopAppFile('src/lib/components/layout/navigation-sidebar.svelte');

    expect(sidebar).not.toContain('@tauri-apps/api/event');
  });
});

// ============================================================================
// AppShell — data-plane-ready reload
// ============================================================================

describe('AppShell data-plane-ready reload', () => {
  it('reloads schemas and collections when the daemon data plane is ready', () => {
    const shell = readDesktopAppFile('src/lib/components/layout/app-shell.svelte');
    const listener = shell.indexOf('listen(DATA_PLANE_READY_EVENT');

    expect(listener, 'app-shell must listen for DATA_PLANE_READY_EVENT').toBeGreaterThan(-1);
    const handler = shell.slice(listener, listener + 300);
    expect(handler).toContain('schemasData.loadSchemas()');
    expect(handler).toContain('collectionsData.loadCollections()');
  });

  it('no longer listens for the legacy capability-probe event', () => {
    const shell = readDesktopAppFile('src/lib/components/layout/app-shell.svelte');
    // Built from fragments so this test is not itself a hit for the event name.
    const legacyEvent = ['pro', 'tier-detected'].join(':');

    expect(shell).not.toContain(legacyEvent);
  });

  it('names the same event the Rust startup task emits', () => {
    const rust = readDesktopAppFile('app-lib/src/lib.rs');

    expect(DATA_PLANE_READY_EVENT).toBe('daemon:data-plane-ready');
    expect(rust).toContain(`"${DATA_PLANE_READY_EVENT}"`);
  });
});
