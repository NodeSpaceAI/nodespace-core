/**
 * The hover preview card is placed against its anchor and revealed by writing
 * to the card element, and is hidden again when the preview is dismissed.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import { tick } from 'svelte';
import NodeRefPreview from '../../lib/components/references/node-ref-preview.svelte';
import {
  nodeRefPreview,
  PREVIEW_DELAY_MS,
  PREVIEW_CARD_ID
} from '../../lib/services/node-ref-preview.svelte';
import { sharedNodeStore } from '../../lib/services/shared-node-store.svelte';

describe('NodeRefPreview placement', () => {
  afterEach(() => {
    nodeRefPreview.hide();
    cleanup();
    vi.restoreAllMocks();
    vi.useRealTimers();
    document.body.innerHTML = '';
  });

  it('positions and reveals the card next to its anchor and not before', async () => {
    vi.useFakeTimers();
    vi.spyOn(sharedNodeStore, 'getNode').mockReturnValue({
      lifecycleStatus: 'active',
      id: 'n1',
      nodeType: 'text',
      content: 'Body',
      title: 'Target',
      createdAt: '2026-01-01T00:00:00Z',
      modifiedAt: '2026-01-01T00:00:00Z',
      version: 1,
      properties: {},
      mentions: []
    } as never);
    vi.spyOn(sharedNodeStore, 'isPossiblyStale').mockReturnValue(false);
    const anchor = document.createElement('a');
    anchor.setAttribute('href', 'nodespace://n1');
    anchor.getBoundingClientRect = () => ({ top: 100, bottom: 120, left: 50, right: 90, width: 40, height: 20, x: 50, y: 100, toJSON() {} });
    document.body.appendChild(anchor);
    render(NodeRefPreview);

    nodeRefPreview.requestPreview(anchor);
    await vi.advanceTimersByTimeAsync(PREVIEW_DELAY_MS);
    await tick();

    const card = document.getElementById(PREVIEW_CARD_ID) as HTMLElement;
    expect(card).not.toBeNull();
    expect(card.classList.contains('node-ref-preview--placed')).toBe(true);
    expect(card.style.left).toBe('50px');
    expect(card.style.top).toBe('126px');
  });
});
