/**
 * The Comments panel and its threads: the panel lists a root's comments grouped by
 * node, says when they are unavailable without showing a count, and adds a comment on
 * the node it is open on; a thread shows an author only when one is recorded, offers
 * Edit and Delete only where the reader may change the comment, asks before deleting and
 * says how many replies go with the comment, and replies one level deep.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup, fireEvent, waitFor, within } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import type { CommentRange, CommentThread, Node } from '$lib/types';

const mockGetRootComments = vi.fn<(rootId: string) => Promise<CommentThread[]>>();
const mockCreateComment =
  vi.fn<(targetId: string, content: string, selection?: CommentRange | null) => Promise<Node>>();
const mockReply = vi.fn<(commentId: string, content: string) => Promise<Node>>();
const mockDelete = vi.fn<(id: string, version: number) => Promise<unknown>>();
const mockEdit = vi.fn<(id: string, content: string, version: number) => Promise<Node>>();
vi.mock('$lib/services/backend-adapter', () => ({
  backendAdapter: {
    getRootComments: (rootId: string) => mockGetRootComments(rootId),
    createComment: (targetId: string, content: string, selection?: CommentRange | null) =>
      mockCreateComment(targetId, content, selection),
    getHighlights: async () => ({ displayedText: null, highlights: [] }),
    replyToComment: (commentId: string, content: string) => mockReply(commentId, content),
    deleteComment: (id: string, version: number) => mockDelete(id, version),
    editComment: (id: string, content: string, version: number) => mockEdit(id, content, version)
  }
}));

import CommentsPanel from '$lib/components/comments/comments-panel.svelte';
import { commentsStore } from '$lib/stores/comments.svelte';
import { buildNode } from '../helpers/builders';

function node(id: string, nodeType: string, content: string, version = 1): Node {
  return buildNode({
    id,
    nodeType,
    content,
    version,
    createdAt: '2026-12-01T10:00:00Z',
    modifiedAt: '2026-12-01T10:00:00Z'
  });
}

function thread(
  id: string,
  targetId: string,
  content: string,
  replies: Node[] = [],
  authors: CommentThread['authors'] = {},
  locked: string[] = []
): CommentThread {
  return {
    comment: node(id, 'comment', content, 3),
    targetId,
    range: null,
    highlight: null,
    highlightLost: false,
    replies,
    authors,
    locked
  };
}

let detach: (() => void) | null = null;

async function openPanel(
  threads: CommentThread[] | Error,
  targetId = 'root',
  selection: CommentRange | null = null
) {
  if (threads instanceof Error) mockGetRootComments.mockRejectedValue(threads);
  else mockGetRootComments.mockResolvedValue(threads);
  detach = commentsStore.attach('root');
  await waitFor(() => expect(commentsStore.get('root')?.status).not.toBe('loading'));
  return render(CommentsPanel, {
    props: { rootId: 'root', paneId: 'pane', targetId, activeCommentId: null, selection }
  });
}

/** A range comment made at `minute` past ten, drawn or with its highlight lost. */
function onRange(id: string, minute: number, lost: boolean): CommentThread {
  const range = { start: 0, end: 5, quote: `quote ${id}` };
  const made = `2026-12-01T10:${String(minute).padStart(2, '0')}:00Z`;
  return {
    ...thread(id, 'child', `Comment ${id}`),
    comment: { ...node(id, 'comment', `Comment ${id}`, 3), createdAt: made },
    range,
    highlight: lost ? null : range,
    highlightLost: lost
  };
}

describe('CommentsPanel', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    cleanup();
    detach?.();
    detach = null;
  });

  it('groups threads by the node they are on, in the order given, with the total', async () => {
    const { container, getByText } = await openPanel([
      thread('c1', 'root', 'On the root', [node('r1', 'comment', 'Agreed')]),
      thread('c2', 'child', 'On the child')
    ]);

    const groups = [...container.querySelectorAll('[data-comment-group]')];
    expect(groups.map((g) => g.getAttribute('data-comment-group'))).toEqual(['root', 'child']);
    expect(container.querySelector('.comments-panel__count')?.textContent).toBe('3');
    getByText('Agreed');
  });

  it("separates the root's comments from its descendants' when there are both", async () => {
    const { container } = await openPanel([
      thread('c1', 'root', 'On the root'),
      thread('c2', 'child', 'On the child'),
      thread('c3', 'grandchild', 'On the grandchild')
    ]);

    const list = container.querySelector('[data-comments-list]') as HTMLElement;
    const order = [...list.children].map(
      (el) =>
        el.getAttribute('data-comment-group') ??
        (el.hasAttribute('data-comments-separator') ? '---' : '?')
    );
    expect(order).toEqual(['root', '---', 'child', 'grandchild']);
  });

  it.each([
    ['only the root', [thread('c1', 'root', 'On the root')]],
    ['only descendants', [thread('c2', 'child', 'One'), thread('c3', 'other', 'Two')]]
  ])('shows no separator when there are %s comments', async (_case, threads) => {
    const { container } = await openPanel(threads);

    expect(container.querySelector('[data-comments-separator]')).toBeNull();
  });

  it('says comments are unavailable when the daemon cannot be reached, with no count', async () => {
    const { container, getByText } = await openPanel(new Error('unreachable'));

    getByText(/Comments are unavailable/);
    expect(container.querySelector('.comments-panel__count')).toBeNull();
    expect(container.querySelector('[data-comments-composer]')).toBeNull();
  });

  it('adds a comment on the node it is open on', async () => {
    const { getByLabelText, getByRole } = await openPanel([], 'child');
    mockCreateComment.mockResolvedValue(node('c9', 'comment', 'New'));

    await fireEvent.input(getByLabelText('New comment'), { target: { value: 'New' } });
    await fireEvent.click(getByRole('button', { name: 'Comment' }));

    await waitFor(() => expect(mockCreateComment).toHaveBeenCalledWith('child', 'New', null));
  });

  it('adds a comment on selected text, showing its quote, and marks the new comment open', async () => {
    const selection = { start: 5, end: 14, quote: '\uFFFC for two' };
    const { getByLabelText, getByRole, container } = await openPanel([], 'child', selection);
    commentsStore.openPanelOnSelection('pane', 'root', 'child', selection);
    mockCreateComment.mockResolvedValue(node('c9', 'comment', 'Why?'));

    expect(container.querySelector('[data-comments-selection]')?.textContent).toBe('@ for two');
    const box = getByLabelText('New comment');
    expect(box.getAttribute('placeholder')).toBe('Comment on the selected text');
    await fireEvent.input(box, { target: { value: 'Why?' } });
    await fireEvent.click(getByRole('button', { name: 'Comment' }));

    await waitFor(() => expect(mockCreateComment).toHaveBeenCalledWith('child', 'Why?', selection));
    await waitFor(() =>
      expect(commentsStore.panel('pane', 'root')).toEqual({
        targetId: 'child',
        activeCommentId: 'c9',
        align: false,
        selection: null
      })
    );
  });

  it('asks for the text to be selected again when a comment on a selection is refused', async () => {
    const selection = { start: 5, end: 14, quote: '￼ for two' };
    const { getByLabelText, getByRole, findByText } = await openPanel([], 'child', selection);
    mockCreateComment.mockRejectedValue(new Error('does not show the quote'));

    await fireEvent.input(getByLabelText('New comment'), { target: { value: 'Why?' } });
    await fireEvent.click(getByRole('button', { name: 'Comment' }));

    expect(
      await findByText('Could not add the comment. If the text changed, select it again.')
    ).toBeTruthy();
  });

  it('lists a lost highlight among the whole-node comments, struck through as text changed', async () => {
    // As the daemon orders them: range comments, then whole-node ones, oldest first.
    const whole = {
      ...thread('w', 'child', 'Comment w'),
      comment: { ...node('w', 'comment', 'Comment w', 3), createdAt: '2026-12-01T10:02:00Z' }
    };
    const { container } = await openPanel([
      onRange('lost', 1, true),
      onRange('drawn', 3, false),
      whole
    ]);

    const bodies = [...container.querySelectorAll('[data-comment-group="child"] .thread')].map(
      (el) => el.getAttribute('data-comment-thread')
    );
    expect(bodies).toEqual(['drawn', 'lost', 'w']);
    const lost = container.querySelector('.thread__quote--lost') as HTMLElement;
    expect(lost.querySelector('s')?.textContent).toBe('quote lost');
    within(lost).getByText('text changed');
  });

  it('shows an author only when one is recorded', async () => {
    const { container, getByText } = await openPanel([
      thread('c1', 'root', 'Signed', [], {
        c1: { id: 'p1', title: 'Ada Lovelace', nodeType: 'person' }
      }),
      thread('c2', 'root', 'Unsigned')
    ]);

    getByText('Ada Lovelace');
    const unsigned = container.querySelector('[data-comment-id="c2"]');
    expect(unsigned?.querySelector('.comment__author')).toBeNull();
  });

  it('asks before deleting, says how many replies go, and deletes at the shown version', async () => {
    const { container, getByText, getByRole } = await openPanel([
      thread('c1', 'root', 'Parent', [node('r1', 'comment', 'One'), node('r2', 'comment', 'Two')])
    ]);
    mockDelete.mockResolvedValue({ id: 'c1', deletedCount: 3 });

    const comment = container.querySelector('[data-comment-id="c1"]') as HTMLElement;
    await fireEvent.click(comment.querySelector('[aria-label="Delete"]') as HTMLElement);
    getByText('Delete this comment and its 2 replies?');
    expect(mockDelete).not.toHaveBeenCalled();

    const confirm = getByRole('alert');
    await fireEvent.click(within(confirm).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(mockDelete).toHaveBeenCalledWith('c1', 3));
  });

  it('saves an edit at the version shown, and a cancelled edit writes nothing', async () => {
    const { container, getByRole } = await openPanel([thread('c1', 'root', 'Before')]);
    mockEdit.mockResolvedValue(node('c1', 'comment', 'After', 4));
    const comment = () => container.querySelector('[data-comment-id="c1"]') as HTMLElement;

    await fireEvent.click(comment().querySelector('[aria-label="Edit"]') as HTMLElement);
    await fireEvent.input(within(comment()).getByLabelText('Edit comment'), {
      target: { value: 'Changed my mind' }
    });
    await fireEvent.click(getByRole('button', { name: 'Cancel' }));
    expect(mockEdit).not.toHaveBeenCalled();
    expect(comment().querySelector('textarea')).toBeNull();

    await fireEvent.click(comment().querySelector('[aria-label="Edit"]') as HTMLElement);
    await fireEvent.input(within(comment()).getByLabelText('Edit comment'), {
      target: { value: 'After' }
    });
    await fireEvent.click(getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(mockEdit).toHaveBeenCalledWith('c1', 'After', 3));
  });

  it('says an edit failed, keeps the text, and reads the comments again', async () => {
    const { container, getByRole, findByRole } = await openPanel([thread('c1', 'root', 'Before')]);
    mockEdit.mockRejectedValue(new Error('VERSION_CONFLICT'));
    const comment = () => container.querySelector('[data-comment-id="c1"]') as HTMLElement;
    await fireEvent.click(comment().querySelector('[aria-label="Edit"]') as HTMLElement);
    await fireEvent.input(within(comment()).getByLabelText('Edit comment'), {
      target: { value: 'After' }
    });
    mockGetRootComments.mockClear();

    await fireEvent.click(getByRole('button', { name: 'Save' }));

    expect((await findByRole('alert')).textContent).toContain('Could not save the edit');
    expect((within(comment()).getByLabelText('Edit comment') as HTMLTextAreaElement).value).toBe(
      'After'
    );
    await waitFor(() => expect(mockGetRootComments).toHaveBeenCalledWith('root'));
  });

  it('offers Edit and Delete only on the comments and replies the reader may change', async () => {
    const { container } = await openPanel([
      thread(
        'c1',
        'root',
        "Someone else's",
        [node('r1', 'comment', 'Mine'), node('r2', 'comment', 'Theirs')],
        {},
        ['c1', 'r2']
      ),
      thread('c2', 'root', 'Mine too')
    ]);
    const actions = (id: string) => {
      const entry = container.querySelector(`[data-comment-id="${id}"]`) as HTMLElement;
      return ['Edit', 'Delete'].filter((name) => entry.querySelector(`[aria-label="${name}"]`));
    };

    expect(actions('c1')).toEqual([]);
    expect(actions('r2')).toEqual([]);
    expect(actions('r1')).toEqual(['Edit', 'Delete']);
    expect(actions('c2')).toEqual(['Edit', 'Delete']);
  });

  it('closes an open edit, or delete question, when its comment is read again as locked', async () => {
    const { container, getByText, queryByText } = await openPanel([
      thread('c1', 'root', 'Mine', [node('r1', 'comment', 'Reply')])
    ]);
    const entry = (id: string) =>
      container.querySelector(`[data-comment-id="${id}"]`) as HTMLElement;
    const readAgainLocked = async (locked: string[]) => {
      mockGetRootComments.mockResolvedValue([
        thread('c1', 'root', 'Mine', [node('r1', 'comment', 'Reply')], {}, locked)
      ]);
      await commentsStore.refresh('root');
    };

    await fireEvent.click(entry('c1').querySelector('[aria-label="Edit"]') as HTMLElement);
    expect(within(entry('c1')).getByLabelText('Edit comment')).toBeTruthy();
    await readAgainLocked(['c1']);
    await waitFor(() => expect(entry('c1').querySelector('textarea')).toBeNull());
    getByText('Mine');

    await fireEvent.click(entry('r1').querySelector('[aria-label="Delete"]') as HTMLElement);
    getByText('Delete this reply?');
    await readAgainLocked(['c1', 'r1']);
    await waitFor(() => expect(queryByText('Delete this reply?')).toBeNull());
  });

  it('offers Reply on a thread whose comment and replies are all locked', async () => {
    const { getByRole, getByLabelText } = await openPanel([
      thread('c1', 'root', 'Not mine', [node('r1', 'comment', 'Nor this')], {}, ['c1', 'r1'])
    ]);
    mockReply.mockResolvedValue(node('r2', 'comment', 'Mine'));

    await fireEvent.click(getByRole('button', { name: 'Reply' }));
    await fireEvent.input(getByLabelText('Reply'), { target: { value: 'Mine' } });
    await fireEvent.click(getByRole('button', { name: 'Reply' }));

    await waitFor(() => expect(mockReply).toHaveBeenCalledWith('c1', 'Mine'));
  });

  it('offers one Reply per thread, and none on a reply', async () => {
    const { getAllByRole, getByLabelText, getByRole } = await openPanel([
      thread('c1', 'root', 'Parent', [node('r1', 'comment', 'One')])
    ]);
    expect(getAllByRole('button', { name: 'Reply' })).toHaveLength(1);
    mockReply.mockResolvedValue(node('r2', 'comment', 'Two'));

    await fireEvent.click(getByRole('button', { name: 'Reply' }));
    await fireEvent.input(getByLabelText('Reply'), { target: { value: 'Two' } });
    await fireEvent.click(getByRole('button', { name: 'Reply' }));

    await waitFor(() => expect(mockReply).toHaveBeenCalledWith('c1', 'Two'));
  });
});

/**
 * A comment's text is markdown: a comment and a reply render it as a node's text is
 * rendered, raw HTML in it stays text, an edit opens the raw text, line breaks are kept,
 * and a range comment's quote is shown as it was quoted.
 */
describe('CommentThread markdown', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    cleanup();
    detach?.();
    detach = null;
  });

  /** The rendered body of the comment or reply `id`. */
  function body(container: HTMLElement, id: string): HTMLElement {
    return container.querySelector(`[data-comment-id="${id}"] .comment__body`) as HTMLElement;
  }

  const cases: Array<[string, string, (el: HTMLElement) => void]> = [
    [
      'inline code',
      'Run `bun run test` here',
      (el) =>
        expect(el.querySelector('code.markdown-code-inline')?.textContent).toBe('bun run test')
    ],
    [
      'bold',
      'This is **important**',
      (el) => expect(el.querySelector('.markdown-bold')?.textContent).toBe('important')
    ],
    [
      'italics',
      'This is *subtle*',
      (el) => expect(el.querySelector('.markdown-italic')?.textContent).toBe('subtle')
    ],
    [
      'a link',
      'See [the docs](https://example.com/docs)',
      (el) => {
        const link = el.querySelector('a');
        expect(link?.getAttribute('href')).toBe('https://example.com/docs');
        expect(link?.textContent).toBe('the docs');
      }
    ],
    [
      'a list',
      '- first\n- second',
      (el) => {
        const items = [...el.querySelectorAll('ul > li')].map((li) => li.textContent);
        expect(items).toEqual(['first', 'second']);
      }
    ]
  ];

  for (const [what, text, check] of cases) {
    it(`renders ${what} in a comment`, async () => {
      const { container } = await openPanel([thread('c1', 'root', text)]);
      check(body(container, 'c1'));
      expect(body(container, 'c1').textContent).not.toContain(text);
    });

    it(`renders ${what} in a reply`, async () => {
      const { container } = await openPanel([
        thread('c1', 'root', 'Parent', [node('r1', 'comment', text)])
      ]);
      check(body(container, 'r1'));
      expect(body(container, 'r1').textContent).not.toContain(text);
    });
  }

  it('renders an ordered and a bullet list that each follow a blank line', async () => {
    const text = 'Steps:\n\n1. Open the panel\n2. Read it\n\nNotes:\n\n- one `a.ts`\n- two';
    const { container } = await openPanel([thread('c1', 'root', text)]);
    const el = body(container, 'c1');

    expect([...el.querySelectorAll('ol > li')].map((li) => li.textContent)).toEqual([
      'Open the panel',
      'Read it'
    ]);
    expect([...el.querySelectorAll('ul > li')].map((li) => li.textContent)).toEqual([
      'one a.ts',
      'two'
    ]);
    expect(el.querySelector('ul code.markdown-code-inline')?.textContent).toBe('a.ts');
    expect([...el.querySelectorAll(':scope > p')].map((p) => p.textContent)).toEqual([
      'Steps:',
      'Notes:'
    ]);
  });

  it('keeps a paragraph after a list and a blank line out of the list', async () => {
    const { container } = await openPanel([thread('c1', 'root', '- a\n- b\n\nAfter the list.')]);
    const el = body(container, 'c1');

    expect([...el.querySelectorAll('ul > li')].map((li) => li.textContent)).toEqual(['a', 'b']);
    expect(el.querySelector(':scope > p')?.textContent).toBe('After the list.');
  });

  it('shows an HTML tag or a script in a comment as text and runs nothing', async () => {
    const text =
      '<b>bold?</b> <script>window.__commentRan = true</script><img src=x onerror="window.__commentRan = true">';
    const { container } = await openPanel([thread('c1', 'root', text)]);
    const el = body(container, 'c1');

    expect(el.querySelector('b, script, img')).toBeNull();
    expect(el.textContent).toContain('<b>bold?</b>');
    expect(el.textContent).toContain('<script>window.__commentRan = true</script>');
    expect(el.textContent).toContain('<img src=x onerror=');
    expect((window as unknown as { __commentRan?: boolean }).__commentRan).toBeUndefined();
  });

  it('opens an edit on the raw markdown and saves the text as written', async () => {
    const raw = 'Run `bun run test` and **check**\n- one';
    const { container, getByRole } = await openPanel([thread('c1', 'root', raw)]);
    mockEdit.mockResolvedValue(node('c1', 'comment', `${raw}\n- two`, 4));
    const comment = () => container.querySelector('[data-comment-id="c1"]') as HTMLElement;

    await fireEvent.click(comment().querySelector('[aria-label="Edit"]') as HTMLElement);
    const editor = within(comment()).getByLabelText('Edit comment') as HTMLTextAreaElement;
    expect(editor.value).toBe(raw);

    await fireEvent.input(editor, { target: { value: `${raw}\n- two` } });
    await fireEvent.click(getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(mockEdit).toHaveBeenCalledWith('c1', `${raw}\n- two`, 3));
  });

  it('keeps the line breaks of a comment, and a blank line as space between paragraphs', async () => {
    const { container } = await openPanel([
      thread('c1', 'root', 'line one\nline two\n\nline four')
    ]);
    const el = body(container, 'c1');

    // A line break is a <br> inside its paragraph; a blank line separates two
    // paragraphs and is drawn as a <br> between them.
    expect([...el.children].map((n) => n.nodeName)).toEqual(['P', 'BR', 'P']);
    const shown = [...el.querySelectorAll('p')].map((p) =>
      p.innerHTML.replace(/<!---->/g, '').replace(/ class="[^"]*"/g, '')
    );
    expect(shown).toEqual(['line one<br>line two', 'line four']);
  });

  it("shows a range comment's quote as it was quoted, not rendered", async () => {
    const quoted = {
      ...onRange('q', 1, false),
      range: { start: 0, end: 12, quote: '**not bold**' },
      highlight: { start: 0, end: 12, quote: '**not bold**' }
    };
    const { container } = await openPanel([quoted]);
    const quote = container.querySelector('.thread__quote') as HTMLElement;

    expect(quote.textContent?.trim()).toBe('**not bold**');
    expect(quote.querySelector('.markdown-bold')).toBeNull();
  });
});
