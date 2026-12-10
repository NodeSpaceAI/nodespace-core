/**
 * Blank lines in the view-mode renderer: with block elements on (quote blocks and
 * comments), a blank line separates blocks as markdown says, so a list after one is a
 * list; with them off (a node's text), a blank line still shows as an empty line and
 * list syntax stays text.
 */
import { describe, it, expect, afterEach } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import ViewModeRenderer from '$lib/design/components/view-mode-renderer.svelte';

/** The element names and text a rendering is made of, comments dropped. */
function shape(container: HTMLElement): string {
  return container.innerHTML.replace(/<!---->/g, '').replace(/ class="[^"]*"/g, '');
}

describe('ViewModeRenderer blank lines', () => {
  afterEach(() => cleanup());

  it('renders a list after a blank line in a quote block', () => {
    // As a quote block passes its text: the stored "> " lines, and the text without them.
    const content = '> Intro\n> \n> - first\n> - second\n> \n> After.';
    const displayContent = 'Intro\n\n- first\n- second\n\nAfter.';
    const { container } = render(ViewModeRenderer, {
      props: { content, displayContent, enableBlockElements: true }
    });

    expect([...container.querySelectorAll('ul > li')].map((li) => li.textContent)).toEqual([
      'first',
      'second'
    ]);
    expect([...container.querySelectorAll('p')].map((p) => p.textContent)).toEqual([
      'Intro',
      'After.'
    ]);
  });

  it('adds no line after a heading with block elements on: the heading keeps its own spacing', () => {
    const { container } = render(ViewModeRenderer, {
      props: { content: '## Title\n\nText under it.', enableBlockElements: true }
    });

    expect([...container.children].map((n) => n.nodeName)).toEqual(['H2', 'P']);
  });

  it("keeps a blank line in a node's text as an empty line, with list syntax as text", () => {
    const { container } = render(ViewModeRenderer, {
      props: { content: 'Intro\n\n1. one\n- two' }
    });

    expect(container.querySelector('ol, ul, p')).toBeNull();
    expect(shape(container)).toBe('Intro<br><br>1. one<br>- two');
  });
});
