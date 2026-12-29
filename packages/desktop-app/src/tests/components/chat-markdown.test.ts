/**
 * ChatMarkdown: renders the real component and reads the DOM it produces.
 * nodespace:// URIs become node-card placeholders (hydrated by the inline card), other
 * links become anchors only when their scheme is safe, and the unsafe ones show as text.
 * Sanitising raw HTML needs a real browser DOM and is covered in the browser tier.
 */
/* global HTMLAnchorElement */

import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import { tick } from 'svelte';
import ChatMarkdown from '$lib/components/chat/chat-markdown.svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }),
}));

vi.mock('$lib/services/backend-adapter', () => ({
  backendAdapter: { getNode: vi.fn().mockResolvedValue(undefined) },
}));

vi.mock('$lib/services/shared-node-store.svelte', () => ({
  sharedNodeStore: {
    getNode: vi.fn().mockReturnValue(undefined),
    setNode: vi.fn(),
    currentEpoch: vi.fn().mockReturnValue(0),
    pinNodes: vi.fn(),
    unpinAll: vi.fn(),
  },
}));

afterEach(() => cleanup());

async function renderMarkdown(md: string): Promise<HTMLElement> {
  const { container } = render(ChatMarkdown, { content: md });
  await tick();
  return container as HTMLElement;
}

function placeholders(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>('.ns-node-card-placeholder'));
}

describe('ChatMarkdown rendering', () => {
  it('drops entity-encoded unsafe schemes', async () => {
    for (const u of [
      'javascript&#58;alert(1)',
      'javascript&colon;alert(1)',
      'javascript&#x3A;alert(1)',
      'java&#9;script:alert(1)',
      'java&Tab;script:alert(1)',
      'data&colon;text/html,x',
      'javascript&#58alert(1)',
      'javascript&amp;#58;alert(1)',
      'jav&#x61;script:alert(1)',
      'javascript&unknownref;:alert(1)',
    ]) {
      const container = await renderMarkdown(`[click](${u})`);
      expect(container.querySelector('a'), u).toBeNull();
      cleanup();
    }
  });

  it('keeps a quote in the href from becoming an attribute', async () => {
    const container = await renderMarkdown('[x](<https://a.test/"onmouseover=alert(1)>)');
    for (const el of Array.from(container.querySelectorAll('*'))) {
      expect(el.hasAttribute('onmouseover')).toBe(false);
    }
  });

  it('renders links with unsafe schemes as plain text', async () => {
    for (const u of ['javascript:alert(1)', 'JaVaScRiPt:alert(1)', 'data:text/html,x', 'vbscript:x']) {
      const container = await renderMarkdown(`[click](<${u}>)`);
      expect(container.querySelector('a'), u).toBeNull();
      expect(container.textContent, u).toContain('click');
      cleanup();
    }
  });

  it('renders nodespace:// URIs as node cards, not links', async () => {
    const container = await renderMarkdown('Check this: nodespace://abc-123-def');
    const [card] = placeholders(container);
    expect(card.getAttribute('data-node-id')).toBe('abc-123-def');
    // The only anchor to the node is the one the card itself renders inside its placeholder.
    for (const a of Array.from(container.querySelectorAll('a[href^="nodespace://"]'))) {
      expect(a.closest('.ns-node-card-placeholder')).not.toBeNull();
    }
  });

  it('renders external links as anchors that open outside the app', async () => {
    const container = await renderMarkdown('See [Google](https://google.com)');
    const link = container.querySelector('a') as HTMLAnchorElement;
    expect(link.getAttribute('href')).toBe('https://google.com');
    expect(link.getAttribute('target')).toBe('_blank');
    expect(link.getAttribute('rel')).toBe('noopener noreferrer');
    expect(placeholders(container)).toHaveLength(0);
  });

  it('handles several nodespace:// URIs in one message', async () => {
    const container = await renderMarkdown('Nodes: nodespace://aaa-111 and nodespace://bbb-222');
    expect(placeholders(container).map((p) => p.getAttribute('data-node-id'))).toEqual([
      'aaa-111',
      'bbb-222',
    ]);
  });

  it('keeps the link label as the card display text', async () => {
    const container = await renderMarkdown('[My Document](nodespace://abc-123)');
    const [card] = placeholders(container);
    expect(card.getAttribute('data-display-text')).toBe('My Document');
    expect(card.getAttribute('data-node-id')).toBe('abc-123');
  });

  it('turns a bare nodespace:// URI into a card', async () => {
    const container = await renderMarkdown('nodespace://abc-def-123');
    expect(placeholders(container)[0].getAttribute('data-node-id')).toBe('abc-def-123');
  });

  it('renders nothing for empty content', async () => {
    const container = await renderMarkdown('');
    expect(container.querySelector('.chat-markdown')?.childNodes).toHaveLength(0);
  });

  it('renders markdown around node cards', async () => {
    const container = await renderMarkdown('# Title\n\nSee nodespace://abc-123 for **details**.');
    expect(container.textContent).toContain('Title');
    expect(placeholders(container)).toHaveLength(1);
    expect(container.querySelector('strong')?.textContent).toBe('details');
  });

  it('never keeps a script tag from a link label', async () => {
    const container = await renderMarkdown('[<script>alert(1)</script>](nodespace://abc-123)');
    expect(container.querySelector('script')).toBeNull();
    expect(placeholders(container)[0].getAttribute('data-node-id')).toBe('abc-123');
  });

  it('escapes quotes in the display text so they stay inside the attribute', async () => {
    const container = await renderMarkdown('[He said "hello"](nodespace://abc-123)');
    const [card] = placeholders(container);
    expect(card.getAttribute('data-display-text')).toBe('He said "hello"');
    expect(card.getAttributeNames().sort()).toEqual(
      ['class', 'data-display-text', 'data-node-id'].sort()
    );
  });
});
