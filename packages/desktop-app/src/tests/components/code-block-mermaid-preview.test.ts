/**
 * The Mermaid split preview of a code block, through the real code-block extras
 * component and the real renderer.
 *
 * While a mermaid code block is being edited, the extras show a live preview of the
 * diagram: rendering waits for 300ms without typing, only the last text is rendered,
 * a result that arrives after a newer one is dropped, a diagram that fails shows the
 * syntax-error message, and the preview is gone once editing ends or the language is
 * not mermaid. Only the Mermaid renderer and the highlighter are replaced.
 */

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import { tick } from 'svelte';

vi.mock('$lib/services/mermaid-render', () => ({
  renderMermaid: vi.fn()
}));
vi.mock('$lib/services/syntax-highlight', () => ({
  highlightCode: vi.fn().mockResolvedValue([])
}));

import { renderMermaid } from '$lib/services/mermaid-render';
import CodeBlockExtras from '$lib/design/components/code-block-extras.svelte';
import { CodeBlockState } from '$lib/design/components/code-block-state.svelte';
import { focusManager } from '$lib/services/focus-manager.svelte';
import { createReactiveRow } from '../fixtures/code-block-row.svelte';
import type { RowNode } from '$lib/design/components/row-node.svelte';

const mockRenderMermaid = vi.mocked(renderMermaid);

const SYNTAX_ERROR = 'Syntax error — check your Mermaid definition.';

function fence(language: string, body: string): string {
  return `\`\`\`${language}\n${body}\n\`\`\``;
}

describe('code block Mermaid split preview', () => {
  /** A row whose content the test can change, as typing does. */
  let row: { id: string; content: string };

  function mount(language: string, body: string, editing: boolean) {
    row = createReactiveRow('node-1', fence(language, body));
    if (editing) focusManager.focusNode('node-1', 'default');
    const code = new CodeBlockState(row as unknown as RowNode);
    const view = render(CodeBlockExtras, {
      props: { code, nodeId: 'node-1', wrapper: () => undefined }
    });
    return { code, view };
  }

  beforeEach(() => {
    vi.useFakeTimers();
    mockRenderMermaid.mockReset();
    mockRenderMermaid.mockResolvedValue('<svg><text>diagram</text></svg>');
    focusManager.clearEditing();
  });

  afterEach(() => {
    cleanup();
    focusManager.clearEditing();
    vi.useRealTimers();
  });

  it('shows a rendering placeholder and does not render before the debounce has passed', async () => {
    const { view } = mount('mermaid', 'graph LR\nA-->B', true);
    await tick();

    expect(view.getByText('Rendering…')).toBeTruthy();
    await vi.advanceTimersByTimeAsync(299);
    expect(mockRenderMermaid).not.toHaveBeenCalled();
  });

  it('renders the diagram once, 300ms after the last change, and shows the result', async () => {
    const { view } = mount('mermaid', 'graph LR\nA-->B', true);
    await tick();

    await vi.advanceTimersByTimeAsync(300);
    await tick();

    expect(mockRenderMermaid).toHaveBeenCalledTimes(1);
    expect(mockRenderMermaid).toHaveBeenCalledWith('graph LR\nA-->B', 'node-1-preview', false);
    expect(view.container.querySelector('.mermaid-preview-output')?.innerHTML).toContain(
      '<text>diagram</text>'
    );
    expect(view.queryByText('Rendering…')).toBeNull();
  });

  it('renders only the last text when the code changes again inside the debounce window', async () => {
    mount('mermaid', 'graph LR\nA-->B', true);
    await tick();
    await vi.advanceTimersByTimeAsync(100);

    row.content = fence('mermaid', 'graph LR\nA-->B-->C');
    await tick();
    await vi.advanceTimersByTimeAsync(100);
    row.content = fence('mermaid', 'graph LR\nA-->B-->C-->D');
    await tick();
    await vi.advanceTimersByTimeAsync(300);

    expect(mockRenderMermaid).toHaveBeenCalledTimes(1);
    expect(mockRenderMermaid).toHaveBeenCalledWith(
      'graph LR\nA-->B-->C-->D',
      'node-1-preview',
      false
    );
  });

  it('shows the syntax error message when the diagram cannot be rendered', async () => {
    mockRenderMermaid.mockResolvedValue(null);
    const { view } = mount('mermaid', 'invalid syntax !!', true);
    await tick();

    await vi.advanceTimersByTimeAsync(300);
    await tick();

    expect(view.getByText(SYNTAX_ERROR)).toBeTruthy();
    expect(view.container.querySelector('.mermaid-preview-output')).toBeNull();
  });

  it('drops a slow result that is overtaken by a newer render', async () => {
    let finishFirst: (svg: string | null) => void = () => {};
    mockRenderMermaid
      .mockImplementationOnce(() => new Promise((resolve) => (finishFirst = resolve)))
      .mockResolvedValueOnce('<svg><text>newer</text></svg>');
    const { view } = mount('mermaid', 'graph LR\nA-->B', true);
    await tick();
    await vi.advanceTimersByTimeAsync(300); // first render starts and stays pending

    row.content = fence('mermaid', 'graph LR\nA-->C');
    await tick();
    await vi.advanceTimersByTimeAsync(300); // second render starts and finishes
    await tick();
    finishFirst('<svg><text>older</text></svg>');
    await tick();

    const output = view.container.querySelector('.mermaid-preview-output');
    expect(output?.innerHTML).toContain('newer');
    expect(output?.innerHTML).not.toContain('older');
  });

  it('passes the theme through to the renderer', async () => {
    const { themePreference } = await import('$lib/design/theme');
    const { get } = await import('svelte/store');
    const previous = get(themePreference);
    themePreference.set('dark');
    try {
      mount('mermaid', 'graph LR\nA-->B', true);
      await tick();
      await vi.advanceTimersByTimeAsync(300);

      expect(mockRenderMermaid).toHaveBeenCalledWith('graph LR\nA-->B', 'node-1-preview', true);
    } finally {
      themePreference.set(previous);
    }
  });

  it('shows no preview and renders nothing when the block is not being edited', async () => {
    const { view } = mount('mermaid', 'graph LR\nA-->B', false);
    await tick();
    await vi.advanceTimersByTimeAsync(500);

    expect(view.container.querySelector('.mermaid-split-preview')).toBeNull();
    // The display render is not the preview: no preview id was rendered.
    expect(mockRenderMermaid).not.toHaveBeenCalledWith(
      expect.anything(),
      'node-1-preview',
      expect.anything()
    );
  });

  it('removes the preview and cancels a pending render when editing ends', async () => {
    const { view } = mount('mermaid', 'graph LR\nA-->B', true);
    await tick();
    expect(view.container.querySelector('.mermaid-split-preview')).not.toBeNull();

    focusManager.clearEditing();
    await tick();
    await vi.advanceTimersByTimeAsync(500);

    expect(view.container.querySelector('.mermaid-split-preview')).toBeNull();
    expect(mockRenderMermaid).not.toHaveBeenCalledWith(
      expect.anything(),
      'node-1-preview',
      expect.anything()
    );
  });

  it.each(['typescript', 'javascript', 'python', 'rust', 'bash', 'plaintext'])(
    'shows no preview and renders no diagram for language %s',
    async (language) => {
      const { view } = mount(language, 'some code', true);
      await tick();
      await vi.advanceTimersByTimeAsync(500);

      expect(view.container.querySelector('.mermaid-split-preview')).toBeNull();
      expect(mockRenderMermaid).not.toHaveBeenCalled();
    }
  );
});
