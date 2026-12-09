/**
 * The view parser's rendered text against the daemon's displayed text.
 *
 * The corpus is shared with the Rust displayed-text tests
 * (packages/core/src/utils/displayed_text_test.rs), so a case added there is checked
 * against both: what the app renders and what the daemon anchors range comments to.
 */
import { describe, expect, it } from 'vitest';
import {
  markHighlights,
  parseContent,
  viewDisplayedText,
  type ViewNode
} from '$lib/design/components/view-mode-parser';
import corpusJson from '../../../../core/tests/fixtures/displayed_text_corpus.json';

interface Case {
  name: string;
  content: string;
  displayed: string;
}

const corpus: Case[] = corpusJson;

describe('the view parser renders the displayed text', () => {
  it('reads a non-empty corpus', () => {
    expect(corpus.length).toBeGreaterThan(0);
  });

  it.each(corpus)('$name', ({ content, displayed }) => {
    expect(viewDisplayedText(parseContent(content, true, false))).toBe(displayed);
  });
});

/** The text inside each mark, with the comment it draws. */
function marked(nodes: ViewNode[]): Array<[string, string]> {
  const found: Array<[string, string]> = [];
  const walk = (list: ViewNode[]) => {
    for (const node of list) {
      if (node.type === 'mark') found.push([node.commentId, viewDisplayedText(node.children)]);
      else if ('children' in node) walk(node.children);
    }
  };
  walk(nodes);
  return found;
}

describe('markHighlights', () => {
  const mention = '3f2a1b4c-0000-4000-8000-000000000001';
  const content = `accounts and **two-factor** setup with [[${mention}]] today`;
  const displayed = 'accounts and two-factor setup with ￼ today';
  const parse = () => parseContent(content, true, false);

  it('marks each piece of a range across bold and a mention, keeping their nodes', () => {
    const start = displayed.indexOf('and');
    const end = displayed.indexOf(' today');
    const nodes = markHighlights(parse(), displayed, [{ commentId: 'c1', start, end }]);

    expect(viewDisplayedText(nodes)).toBe(displayed);
    expect(marked(nodes)).toEqual([
      ['c1', 'and '],
      ['c1', 'two-factor'],
      ['c1', ' setup with '],
      ['c1', '￼']
    ]);
    // The bold keeps its own node around its mark.
    const bold = nodes.find((n) => n.type === 'bold');
    expect(bold && 'children' in bold && bold.children[0].type).toBe('mark');
  });

  it('draws nothing where the rendered text is not the displayed text', () => {
    const nodes = markHighlights(parse(), `${displayed} changed`, [
      { commentId: 'c1', start: 0, end: 8 }
    ]);
    expect(marked(nodes)).toEqual([]);
    expect(nodes).toEqual(parse());
  });

  it('marks a range that starts and ends inside one text run', () => {
    const nodes = markHighlights(parse(), displayed, [{ commentId: 'c2', start: 2, end: 6 }]);
    expect(marked(nodes)).toEqual([['c2', 'coun']]);
    expect(viewDisplayedText(nodes)).toBe(displayed);
  });
});
