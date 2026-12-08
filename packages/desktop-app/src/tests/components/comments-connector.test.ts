/**
 * The connector draws straight into the DOM from one effect: it adds the bracket into
 * the node area while mounted, and takes the bracket and every listener away when it
 * unmounts.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render } from '@testing-library/svelte';
import CommentsConnector from '$lib/components/comments/comments-connector.svelte';

function viewer() {
  const host = document.createElement('div');
  const nodeArea = document.createElement('div');
  nodeArea.innerHTML = `
    <div class="node-container"><div data-node-id="a"></div></div>
    <div class="node-container"><div data-node-id="b"></div></div>`;
  host.appendChild(nodeArea);
  document.body.appendChild(host);
  return { host, nodeArea };
}

describe('CommentsConnector', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    vi.restoreAllMocks();
  });

  it('adds a bracket to the node area, and removes it and its scroll listener on unmount', () => {
    const { host, nodeArea } = viewer();
    const added = vi.spyOn(host, 'addEventListener');
    const removed = vi.spyOn(host, 'removeEventListener');

    const { unmount } = render(CommentsConnector, {
      target: host,
      props: { host, nodeArea, rowIds: ['a', 'b'], targetId: 'a', align: true }
    });

    expect(nodeArea.querySelectorAll('.comments-bracket')).toHaveLength(1);
    expect(added).toHaveBeenCalledWith('scroll', expect.any(Function), expect.anything());

    unmount();

    expect(nodeArea.querySelector('.comments-bracket')).toBeNull();
    const schedule = added.mock.calls.find(([type]) => type === 'scroll')?.[1];
    expect(removed).toHaveBeenCalledWith('scroll', schedule, expect.anything());
  });

  it('hides the bracket when the open node has no rows shown', () => {
    const { host, nodeArea } = viewer();

    render(CommentsConnector, {
      target: host,
      props: { host, nodeArea, rowIds: ['missing'], targetId: 'missing', align: false }
    });

    const bracket = nodeArea.querySelector<HTMLElement>('.comments-bracket');
    expect(bracket?.style.display).toBe('none');
  });
});
