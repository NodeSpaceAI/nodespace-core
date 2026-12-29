import { describe, it, expect } from 'vitest';
import { NodeState } from '../../lib/services/node-state';
import type { Node } from '../../lib/types';
import { buildNode } from '../helpers/builders';

const node = (over: Partial<Node> = {}): Node =>
  buildNode({
    id: 'n1',
    nodeType: 'text',
    content: 'base',
    version: 1,
    properties: {},
    mentions: [],
    createdAt: '2024-01-01T00:00:00.000Z',
    modifiedAt: '2024-01-01T00:00:00.000Z',
    ...over
  });

describe('NodeState version rule', () => {
  it('drops a lower version and takes an equal or higher one', () => {
    const state = new NodeState();
    state.applyConfirmed(node({ version: 3, content: 'v3' }));
    expect(state.applyConfirmed(node({ version: 2, content: 'v2' })).applied).toBe(false);
    expect(state.getConfirmed('n1')?.content).toBe('v3');
    expect(state.applyConfirmed(node({ version: 3, content: 'v3b' })).applied).toBe(true);
    expect(state.applyConfirmed(node({ version: 4, content: 'v4' })).newer).toBe(true);
    expect(state.getConfirmed('n1')?.content).toBe('v4');
  });
});

describe('NodeState overlay', () => {
  it('shows the newest patch per field and confirmed elsewhere', () => {
    const state = new NodeState();
    state.applyConfirmed(node({ content: 'a', nodeType: 'text' }));
    state.addPatch('n1', { content: 'b' });
    state.addPatch('n1', { content: 'c' });
    expect(state.overlay('n1')?.content).toBe('c');
    expect(state.overlay('n1')?.version).toBe(1);
  });

  it('merges property patches key by key', () => {
    const state = new NodeState();
    state.applyConfirmed(node({ properties: { a: 1, b: 2 } }));
    state.addPatch('n1', { properties: { b: 3 } });
    expect(state.overlay('n1')?.properties).toEqual({ a: 1, b: 3 });
    state.applyConfirmed(node({ version: 2, properties: { a: 9, b: 2 } }));
    expect(state.overlay('n1')?.properties).toEqual({ a: 9, b: 3 });
  });

  it('rolls back by dropping the patch, with no snapshot', () => {
    const state = new NodeState();
    state.applyConfirmed(node({ content: 'a' }));
    const first = state.addPatch('n1', { content: 'b' });
    state.addPatch('n1', { content: 'c' });
    state.dropPatch('n1', first);
    expect(state.overlay('n1')?.content).toBe('c');
  });

  it('builds a created node from its patches until the daemon confirms it', () => {
    const state = new NodeState();
    const patch = state.addPatch('n1', node({ content: 'new' }));
    expect(state.overlay('n1')?.content).toBe('new');
    state.applyConfirmed(node({ content: 'new', version: 1 }));
    state.dropPatch('n1', patch);
    expect(state.hasPatches('n1')).toBe(false);
    expect(state.overlay('n1')?.content).toBe('new');
  });
});

describe('NodeState conflicts', () => {
  it('names a patched field the remote update changed, and only that one', () => {
    const state = new NodeState();
    state.applyConfirmed(node({ content: 'a', properties: { p: 1, q: 1 } }));
    state.addPatch('n1', { content: 'mine', properties: { p: 2 } });
    const result = state.applyConfirmed(
      node({ version: 2, content: 'theirs', properties: { p: 1, q: 5 } })
    );
    expect(result.applied).toBe(true);
    expect(result.conflictingFields).toEqual(['content']);
    expect(state.overlay('n1')?.content).toBe('mine');
    expect(state.overlay('n1')?.properties).toEqual({ p: 2, q: 5 });
  });
});

describe('NodeState local-only patches', () => {
  it('coalesces a local-only patch that a newer local-only patch sets again', () => {
    const state = new NodeState();
    state.applyConfirmed(node());
    state.addPatch('n1', { title: 'a' }, { localOnly: true });
    state.addPatch('n1', { title: 'ab' }, { localOnly: true });
    state.addPatch('n1', { title: 'abc' }, { localOnly: true });
    expect(state.getPatches('n1')).toHaveLength(1);
    expect(state.overlay('n1')?.title).toBe('abc');
  });

  it('keeps a local-only patch that sets keys no newer patch sets', () => {
    const state = new NodeState();
    state.applyConfirmed(node());
    state.addPatch('n1', { title: 'a' }, { localOnly: true });
    state.addPatch('n1', { content: 'b' }, { localOnly: true });
    expect(state.getPatches('n1')).toHaveLength(2);
  });

  it('is superseded by a newer confirmed node, unless the caller says it is not', () => {
    const state = new NodeState();
    state.applyConfirmed(node());
    state.addPatch('n1', { title: 'preview' }, { localOnly: true });
    state.applyConfirmed(node({ version: 2 }), false);
    expect(state.overlay('n1')?.title).toBe('preview');
    state.applyConfirmed(node({ version: 3 }));
    expect(state.hasPatches('n1')).toBe(false);
  });

  it('is never named as a conflict', () => {
    const state = new NodeState();
    state.applyConfirmed(node({ title: 'x' }));
    state.addPatch('n1', { title: 'preview' }, { localOnly: true });
    expect(state.applyConfirmed(node({ version: 2, title: 'y' }), false).conflictingFields).toEqual(
      []
    );
  });
});

describe('NodeState overlay of covered patches', () => {
  it('applies the patches up to and including the newest one asked for', () => {
    const state = new NodeState();
    state.applyConfirmed(node());
    const first = state.addPatch('n1', { content: 'one' });
    state.addPatch('n1', { content: 'two' });
    expect(state.overlay('n1', [first])?.content).toBe('one');
    expect(state.overlay('n1')?.content).toBe('two');
  });
});
