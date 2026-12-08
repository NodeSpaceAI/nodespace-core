/**
 * A selection in a node's rendered view, mapped to the node's displayed text: a mention
 * counts as one character and is selected whole, a line break as one, and nothing maps
 * when the view does not render the daemon's displayed text.
 */
import { describe, expect, it } from 'vitest';
import {
  displayedOffsetTo,
  selectedDisplayedRange,
  viewElementDisplayedText
} from '$lib/utils/displayed-text-offset';

const MENTION = '￼';

/** "meet <IT help desk> for <b>two-factor</b> setup<br>next" */
function view(): HTMLElement {
  const element = document.createElement('div');
  element.innerHTML =
    'meet <a href="nodespace://3f2a1b4c-0000-4000-8000-000000000001" class="ns-noderef">IT help desk</a>' +
    ' for <span class="markdown-bold">two-factor</span> setup<br>next';
  document.body.append(element);
  return element;
}

const displayed = `meet ${MENTION} for two-factor setup\nnext`;

function rangeOver(start: Node, startOffset: number, end: Node, endOffset: number): Range {
  const range = document.createRange();
  range.setStart(start, startOffset);
  range.setEnd(end, endOffset);
  return range;
}

describe('displayed text of a view', () => {
  it('counts a mention as one character and a line break as one', () => {
    expect(viewElementDisplayedText(view())).toBe(displayed);
  });

  it('maps a position inside a mention to its start or its end', () => {
    const element = view();
    const title = element.querySelector('a')!.firstChild!;
    expect(displayedOffsetTo(element, title, 3, 'start')).toBe(5);
    expect(displayedOffsetTo(element, title, 3, 'end')).toBe(6);
  });

  it('maps a position after a line break and outside the view', () => {
    const element = view();
    const next = element.lastChild!;
    expect(displayedOffsetTo(element, next, 2, 'start')).toBe(displayed.indexOf('next') + 2);
    expect(displayedOffsetTo(element, document.body, 0, 'start')).toBeNull();
  });
});

describe('selectedDisplayedRange', () => {
  it('gives the start, end and quote of a selection over a mention and bold', () => {
    const element = view();
    const title = element.querySelector('a')!.firstChild!;
    const bold = element.querySelector('.markdown-bold')!.firstChild!;
    const range = rangeOver(title, 4, bold, 3);

    expect(selectedDisplayedRange(element, range, displayed)).toEqual({
      start: 5,
      end: 14,
      quote: `${MENTION} for two`
    });
  });

  it('maps nothing when the view does not render the displayed text', () => {
    const element = view();
    const bold = element.querySelector('.markdown-bold')!.firstChild!;
    const range = rangeOver(bold, 0, bold, 3);
    expect(selectedDisplayedRange(element, range, `${displayed} changed`)).toBeNull();
  });

  it('maps nothing for an empty or blank selection', () => {
    const element = view();
    const text = element.firstChild!;
    expect(selectedDisplayedRange(element, rangeOver(text, 2, text, 2), displayed)).toBeNull();
    expect(selectedDisplayedRange(element, rangeOver(text, 4, text, 5), displayed)).toBeNull();
  });
});
