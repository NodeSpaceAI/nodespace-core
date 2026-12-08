/**
 * Mounts the real ViewModeRenderer with range comment highlights: each is drawn as marks
 * over bold and a link, which keep their own elements, the open comment's marks are set
 * apart, and nothing is drawn when the rendered text is not the daemon's displayed text.
 */
import { describe, it, expect, afterEach } from 'vitest';
import { mount, unmount } from 'svelte';
import ViewModeRenderer from '$lib/design/components/view-mode-renderer.svelte';
import { viewElementDisplayedText } from '$lib/utils/displayed-text-offset';

const cleanups: Array<() => void> = [];
afterEach(() => cleanups.splice(0).forEach((cleanup) => cleanup()));

function render(props: Record<string, unknown>): HTMLElement {
  const target = document.createElement('div');
  document.body.appendChild(target);
  const comp = mount(ViewModeRenderer, { target, props: props as never });
  cleanups.push(() => {
    unmount(comp);
    target.remove();
  });
  return target;
}

const content = 'plan **two-factor** with [the desk](https://a.test) today';
const displayedText = 'plan two-factor with the desk today';
const start = displayedText.indexOf('factor');
const end = displayedText.indexOf(' today');

describe('ViewModeRenderer highlights', () => {
  it('draws a highlight as marks inside bold and a link, and keeps the text', () => {
    const el = render({
      content,
      displayedText,
      highlights: [{ commentId: 'c1', start, end }],
      activeCommentId: null
    });
    const marks = [...el.querySelectorAll('mark[data-comment-id="c1"]')];
    expect(marks.map((m) => m.textContent)).toEqual(['factor', ' with ', 'the desk']);
    expect(marks[0].parentElement?.classList.contains('markdown-bold')).toBe(true);
    expect(marks[2].parentElement?.tagName).toBe('A');
    expect(marks.some((m) => m.classList.contains('comment-highlight--active'))).toBe(false);
    expect(viewElementDisplayedText(el)).toBe(displayedText);
  });

  it("sets the open comment's highlight apart", () => {
    const el = render({
      content,
      displayedText,
      highlights: [{ commentId: 'c1', start, end }],
      activeCommentId: 'c1'
    });
    const marks = [...el.querySelectorAll('mark')];
    expect(marks.length).toBeGreaterThan(0);
    expect(marks.every((m) => m.classList.contains('comment-highlight--active'))).toBe(true);
  });

  it('draws nothing where the rendered text is not the displayed text', () => {
    const el = render({
      content,
      displayedText: 'plan two-factor with the desk tomorrow',
      highlights: [{ commentId: 'c1', start, end }]
    });
    expect(el.querySelector('mark')).toBeNull();
  });
});
