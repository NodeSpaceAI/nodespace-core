import { describe, it, expect } from 'vitest';
import {
  buildChatNode,
  buildNode,
  buildSchemaField,
  buildSchemaNode,
  buildTaskNode
} from './builders';
import { classifyKeys } from './fixture-literal-scan';

const keysOf = (value: object) => new Set(Object.keys(value));

describe('fixture builders', () => {
  it('each builder returns the complete shape of its type', () => {
    expect(classifyKeys(keysOf(buildNode()))).toBe('node');
    expect(classifyKeys(keysOf(buildTaskNode()))).toBe('task');
    expect(classifyKeys(keysOf(buildSchemaNode({ id: 'person' })))).toBe('schemaNode');
    expect(classifyKeys(keysOf(buildChatNode()))).toBe('chat');
    expect(classifyKeys(keysOf(buildSchemaField({ name: 'n', type: 'text' })))).toBe('schemaField');
  });

  it('a test states only what it cares about, and what it states wins', () => {
    expect(buildNode({ id: 'x', content: 'hi' })).toMatchObject({
      id: 'x',
      content: 'hi',
      nodeType: 'text'
    });
    expect(buildTaskNode({ status: 'done' })).toMatchObject({ nodeType: 'task', status: 'done' });
    expect(buildSchemaNode({ id: 'person', isCore: true })).toMatchObject({
      id: 'person',
      content: 'person',
      isCore: true
    });
    expect(buildChatNode({ model: 'm' })).toMatchObject({ nodeType: 'ai-chat-native', model: 'm' });
    expect(buildSchemaField({ name: 'due', type: 'date' })).toMatchObject({
      friendlyName: 'due',
      protection: 'user'
    });
  });

  it('builds a node as active unless the test says otherwise', () => {
    // Tests that read lifecycleStatus (archived nodes, the chat list) depend on this default.
    expect(buildNode().lifecycleStatus).toBe('active');
    expect(buildNode({ lifecycleStatus: 'archived' }).lifecycleStatus).toBe('archived');
    expect(buildNode({ lifecycleStatus: undefined }).lifecycleStatus).toBeUndefined();
  });

  it('keeps extra top-level fields a test sets', () => {
    expect(buildNode({ nodeType: 'invoice', total: 5 })).toMatchObject({ total: 5 });
  });

  it('does not share mutable state between built fixtures', () => {
    const a = buildNode();
    a.properties.touched = true;
    expect(buildNode().properties).toEqual({});
  });
});
