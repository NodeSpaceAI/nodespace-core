/**
 * One builder per core type that frontend tests construct.
 *
 * A test that needs a Node, a task node, a schema field, a schema node or a
 * seeded AI chat node builds it here and states only what it cares about. The
 * full set of fields lives in this file alone, so when a core type gains or
 * changes a field, the builder is the only test code that has to change: the
 * return types below are the generated core types, so the compiler points at
 * exactly this file.
 *
 * `fixture-literal-ceiling.test.ts` counts full literals of these types written
 * outside this file and fails when the count rises, so new tests use these
 * builders instead of repeating the shape.
 */
import type { Node } from '$lib/types/node';
import type { TaskNode } from '$lib/types/task-node';
import type { SchemaField, SchemaNode } from '$lib/types/schema-node';
import type { AiChatNativeNode } from '$lib/types/ai-chat-node';

/** A fixed timestamp, so a built fixture is the same on every run. */
export const FIXTURE_TIME = '2026-01-01T00:00:00Z';

/**
 * Extra top-level fields a test may set on top of a type's own (for example
 * the typed fields of a type the test is not about). They are kept on the result.
 */
type Extra = Record<string, unknown>;

/** The envelope fields every node carries. */
function envelope(id: string, nodeType: string, content: string) {
  return {
    id,
    nodeType,
    content,
    version: 1,
    createdAt: FIXTURE_TIME,
    modifiedAt: FIXTURE_TIME,
    properties: {} as Record<string, unknown>,
    mentions: [] as string[],
    lifecycleStatus: 'active'
  };
}

/**
 * A generic node. A test that needs a node a type refines (a date node, a
 * collection, a query node) names that type as the type argument
 * (`buildNode<DateNode>({ ... })`), and the overrides are then checked against it.
 */
export function buildNode<T extends Node = Node>(
  overrides: NoInfer<Partial<T>> & Extra = {}
): NoInfer<T> {
  const base: Node = envelope('node-1', 'text', 'Test content');
  return { ...base, ...overrides } as T;
}

/** A task node, with the task's own top-level fields. */
export function buildTaskNode(overrides: Partial<TaskNode> & Extra = {}): TaskNode {
  const base: TaskNode = { ...envelope('task-1', 'task', '- [ ] Test task'), status: 'open' };
  return { ...base, ...overrides };
}

/** A schema field. */
export function buildSchemaField(
  overrides: Partial<SchemaField> & { name: string; type: SchemaField['type'] }
): SchemaField {
  const base: SchemaField = {
    name: overrides.name,
    friendlyName: overrides.name,
    type: overrides.type,
    protection: 'user',
    indexed: false
  };
  return { ...base, ...overrides };
}

/** A schema node, whose `id` is the type id it describes. */
export function buildSchemaNode(
  overrides: Partial<SchemaNode> & { id: string } & Extra
): SchemaNode {
  const base: SchemaNode = {
    ...envelope(overrides.id, 'schema', overrides.id),
    isCore: false,
    schemaVersion: 1,
    relationships: [],
    fields: []
  };
  return { ...base, ...overrides };
}

/** A native AI chat node as the store holds it. */
export function buildChatNode(overrides: Partial<AiChatNativeNode> & Extra = {}): AiChatNativeNode {
  const base: AiChatNativeNode = {
    ...envelope('chat-1', 'ai-chat-native', 'Chat'),
    agent: 'nodespace',
    provider: 'native',
    turnStatus: 'idle',
    contextTokens: 0
  };
  return { ...base, ...overrides };
}
