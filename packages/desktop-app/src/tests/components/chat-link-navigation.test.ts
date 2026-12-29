/**
 * Clicking a node link in the app (a chat reply, a page): the click navigates in place,
 * Cmd/Ctrl+Click opens a new tab, Cmd/Ctrl+Shift+Click opens the other pane, and a link
 * to a missing node shows an error instead of navigating. Mounts the real AppShell, whose
 * document-level click handler does this, and clicks real anchors.
 */
/* global HTMLAnchorElement, MouseEventInit */
import { describe, it, expect, afterEach, beforeEach, vi } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

const mockInvoke = vi.fn();
import { mockTauriCore } from '../helpers/mock-tauri-core';
vi.mock('@tauri-apps/api/core', () =>
  mockTauriCore({ invoke: (...args: unknown[]) => mockInvoke(...args) })
);
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
  emit: vi.fn(() => Promise.resolve())
}));

const nav = vi.hoisted(() => ({
  resolveNodeTarget: vi.fn(),
  navigateToNode: vi.fn(),
  navigateToNodeInOtherPane: vi.fn()
}));
vi.mock('$lib/services/navigation-service', () => ({
  getNavigationService: () => nav
}));

vi.mock('$lib/components/layout/navigation-sidebar.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/layout/pane-manager.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/status-bar.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/references/node-ref-preview.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/conflict-toast.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/update-banner.svelte', () => ({ default: () => {} }));
vi.mock('$lib/components/settings/import-options-modal.svelte', () => ({ default: () => {} }));
vi.mock('$lib/stores/update-status.svelte', () => ({
  updateStatus: { init: () => Promise.resolve(), stop: () => {} }
}));

import AppShell from '$lib/components/layout/app-shell.svelte';

const NODE_ID = 'abc-123';
let anchor: HTMLAnchorElement;

function click(modifiers: MouseEventInit = {}): MouseEvent {
  const event = new MouseEvent('click', { bubbles: true, cancelable: true, ...modifiers });
  anchor.dispatchEvent(event);
  return event;
}

describe('node link navigation', () => {
  beforeEach(async () => {
    nav.resolveNodeTarget.mockReset().mockResolvedValue({ nodeId: NODE_ID });
    nav.navigateToNode.mockReset();
    nav.navigateToNodeInOtherPane.mockReset();
    mockInvoke.mockReset().mockImplementation((cmd: string) => {
      if (cmd === 'check_onboarding_status') return Promise.resolve({ completed: true });
      if (cmd === 'should_prompt_identity_backfill') return Promise.resolve(false);
      if (cmd === 'list_databases') return Promise.resolve({ databases: [], defaultDatabaseId: null });
      if (cmd === 'initial_database_id') return Promise.resolve(null);
      return Promise.resolve(cmd === 'get_stale_root_count' ? 0 : []);
    });
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    render(AppShell);

    // A link inside a pane, as a chat reply or page would render it.
    const pane = document.createElement('div');
    pane.setAttribute('data-pane-id', 'pane-a');
    anchor = document.createElement('a');
    anchor.setAttribute('href', `nodespace://${NODE_ID}`);
    anchor.textContent = 'a node';
    pane.appendChild(anchor);
    document.body.appendChild(pane);
  });

  afterEach(() => {
    cleanup();
    document.body.replaceChildren();
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  });

  it('a plain click navigates in place, in the pane the link is in', async () => {
    const event = click();

    await waitFor(() => expect(nav.navigateToNode).toHaveBeenCalledTimes(1));
    expect(nav.navigateToNode).toHaveBeenCalledWith(NODE_ID, false, 'pane-a');
    expect(nav.navigateToNodeInOtherPane).not.toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(true);
  });

  it.each([
    ['Cmd', { metaKey: true }],
    ['Ctrl', { ctrlKey: true }]
  ])('%s+click opens a new tab', async (_name, modifiers) => {
    click(modifiers);

    await waitFor(() => expect(nav.navigateToNode).toHaveBeenCalledTimes(1));
    expect(nav.navigateToNode).toHaveBeenCalledWith(NODE_ID, true, 'pane-a');
    expect(nav.navigateToNodeInOtherPane).not.toHaveBeenCalled();
  });

  it('Cmd+Shift+click opens the other pane, not a new tab', async () => {
    click({ metaKey: true, shiftKey: true });

    await waitFor(() => expect(nav.navigateToNodeInOtherPane).toHaveBeenCalledTimes(1));
    expect(nav.navigateToNodeInOtherPane).toHaveBeenCalledWith(NODE_ID, 'pane-a');
    expect(nav.navigateToNode).not.toHaveBeenCalled();
  });

  it('Shift+click without Cmd or Ctrl navigates in place', async () => {
    click({ shiftKey: true });

    await waitFor(() => expect(nav.navigateToNode).toHaveBeenCalledTimes(1));
    expect(nav.navigateToNode).toHaveBeenCalledWith(NODE_ID, false, 'pane-a');
    expect(nav.navigateToNodeInOtherPane).not.toHaveBeenCalled();
  });

  it('a link to a missing node navigates nowhere', async () => {
    nav.resolveNodeTarget.mockResolvedValue(null);

    click();

    await waitFor(() => expect(nav.resolveNodeTarget).toHaveBeenCalledWith(NODE_ID));
    await new Promise((r) => setTimeout(r, 0));
    expect(nav.navigateToNode).not.toHaveBeenCalled();
    expect(nav.navigateToNodeInOtherPane).not.toHaveBeenCalled();
  });
});
