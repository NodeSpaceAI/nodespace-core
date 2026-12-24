/**
 * The JSON the frontend sends to the Tauri commands, recorded for the seam tests.
 *
 * Each case below drives the real frontend path (the shared node store's typed
 * updates, or the Tauri adapter for the calls that do not go through a typed
 * update) with an update typed by the generated types, and captures the exact
 * `invoke(command, args)` call. The captured calls are compared with
 * `app-lib/tests/fixtures/frontend-wire.json`, which the Rust seam tests send
 * through Tauri's own command dispatch to the real handlers.
 *
 * - A frontend change that alters a command name, an argument name or the
 *   shape of an update fails here until the fixture is regenerated, and a
 *   regenerated fixture that the handler does not accept fails the seam test.
 * - A handler change that renames an argument or a field fails the seam test,
 *   because the fixture still carries the frontend's name.
 *
 * Regenerate with `UPDATE_SEAM_WIRE_FIXTURES=1 bun run test seam-wire-fixtures`.
 */

import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import type {
  CollectionNodeUpdate,
  DatabaseSettingsNodeUpdate,
  Node,
  PersonNodeUpdate,
  PlayNodeUpdate,
  QueryNodeUpdate,
  SkillNodeUpdate,
  TaskNodeUpdate
} from '$lib/types';

// Vitest runs from packages/desktop-app.
const FIXTURE_PATH = resolve(process.cwd(), 'app-lib/tests/fixtures/frontend-wire.json');

/** Stand-ins for the ids and versions the seam test replaces with real ones. */
const ID = 'node-1';
const VERSION = 1;

type Captured = { command: string; args: Record<string, unknown> };

function nodeOf(nodeType: string, typed: Record<string, unknown> = {}): Node {
  return {
    id: ID,
    nodeType,
    content: 'content',
    createdAt: '2026-01-01T00:00:00.000Z',
    modifiedAt: '2026-01-01T00:00:00.000Z',
    version: VERSION,
    properties: {},
    mentions: [],
    lifecycleStatus: 'active',
    ...typed
  } as unknown as Node;
}

describe('frontend wire fixtures for the Tauri seam tests', () => {
  const recorded: Record<string, Captured> = {};
  let calls: Captured[];
  let originalEnv: string | undefined;

  beforeEach(() => {
    originalEnv = process.env.NODE_ENV;
    vi.stubEnv('NODE_ENV', 'development');
    (globalThis.window as Window & { __TAURI__?: unknown }).__TAURI__ = {};
    calls = [];
    vi.doMock('@tauri-apps/api/core', () => ({
      invoke: vi.fn(async (command: string, args: Record<string, unknown>) => {
        // Copy now: the caller may keep mutating what it passed.
        calls.push({ command, args: JSON.parse(JSON.stringify(args ?? {})) });
        return { node: nodeOf('text'), skillComparison: null, id: ID, placement: null };
      })
    }));
    vi.resetModules();
  });

  afterEach(() => {
    delete (globalThis.window as Window & { __TAURI__?: unknown }).__TAURI__;
    if (originalEnv) vi.stubEnv('NODE_ENV', originalEnv);
    vi.unstubAllEnvs();
    vi.doUnmock('@tauri-apps/api/core');
    vi.resetModules();
  });

  /** Run one typed update through the store's real write path. */
  async function viaStore(
    name: string,
    nodeType: string,
    typed: Record<string, unknown>,
    send: (store: import('$lib/services/shared-node-store.svelte').SharedNodeStore) => void
  ) {
    const { SharedNodeStore } = await import('$lib/services/shared-node-store.svelte');
    const { SimplePersistenceCoordinator } = await import(
      '$lib/services/persistence-coordinator'
    );
    SharedNodeStore.resetInstance();
    SimplePersistenceCoordinator.resetInstance();
    const store = SharedNodeStore.getInstance();
    store.setNode(nodeOf(nodeType, typed), { type: 'database', reason: 'initial-load' });
    send(store);
    await vi.waitFor(() => expect(calls).toHaveLength(1));
    recorded[name] = calls[0];
    store.clearAll();
    SharedNodeStore.resetInstance();
  }

  const viewer = { type: 'viewer' as const, viewerId: 'seam-wire-fixtures' };

  it('records every case', async () => {
    // --- task -------------------------------------------------------------
    const taskSet = { priority: 'high', status: 'in_progress' } satisfies TaskNodeUpdate;
    await viaStore('task_set', 'task', { status: 'open' }, (s) =>
      s.updateTaskNode(ID, taskSet, viewer)
    );
    calls = [];
    const taskClear = { priority: null } satisfies TaskNodeUpdate;
    await viaStore('task_clear_priority', 'task', { status: 'open', priority: 'high' }, (s) =>
      s.updateTaskNode(ID, taskClear, viewer)
    );

    // --- person (an emptied field is sent as null, as the form does) -------
    calls = [];
    const personSet = {
      lastName: 'Lovelace',
      email: 'ada@example.com'
    } satisfies PersonNodeUpdate;
    await viaStore('person_set', 'person', { firstName: 'Ada' }, (s) =>
      s.updatePersonNode(ID, personSet, viewer)
    );
    calls = [];
    const personClear = { email: null } satisfies PersonNodeUpdate;
    await viaStore('person_clear_email', 'person', { firstName: 'Ada', email: 'a@b.c' }, (s) =>
      s.updatePersonNode(ID, personClear, viewer)
    );

    // --- query -------------------------------------------------------------
    calls = [];
    const querySet = {
      filters: [
        { type: 'property', operator: 'equals', property: 'status', value: 'open' }
      ],
      viewConfig: { lastView: 'kanban', kanban: { groupBy: 'status' } }
    } satisfies QueryNodeUpdate;
    await viaStore('query_set', 'query', { targetType: 'task', filters: [] }, (s) =>
      s.updateQueryNode(ID, querySet, viewer)
    );
    calls = [];
    const queryClear = { viewConfig: null } satisfies QueryNodeUpdate;
    await viaStore('query_clear_view_config', 'query', { targetType: 'task', filters: [] }, (s) =>
      s.updateQueryNode(ID, queryClear, viewer)
    );

    // --- play ----------------------------------------------------------------
    calls = [];
    const playSet = {
      rules: [
        {
          name: 'greet',
          description: 'Test rule',
          trigger: {
            type: 'graph_event',
            on: 'node_created',
            select: { target_type: 'task' }
          },
          conditions: [{ expr: "node.content == 'hello'", description: 'Test condition' }],
          actions: []
        }
      ],
      description: 'Greets new tasks'
    } as PlayNodeUpdate;
    await viaStore('play_set', 'play', { rules: [] }, (s) => s.updatePlayNode(ID, playSet, viewer));
    calls = [];
    const playClear = { description: null } satisfies PlayNodeUpdate;
    await viaStore('play_clear_description', 'play', { rules: [] }, (s) =>
      s.updatePlayNode(ID, playClear, viewer)
    );

    // --- collection ---------------------------------------------------------
    calls = [];
    const collectionSet = { description: 'Accounts we bill' } satisfies CollectionNodeUpdate;
    await viaStore('collection_set', 'collection', {}, (s) =>
      s.updateCollectionNode(ID, collectionSet, viewer)
    );
    calls = [];
    const collectionClear = { description: null } satisfies CollectionNodeUpdate;
    await viaStore('collection_clear_description', 'collection', { description: 'x' }, (s) =>
      s.updateCollectionNode(ID, collectionClear, viewer)
    );

    // --- skill (the store decides compareSkills from what changed) -----------
    calls = [];
    const skillSet = {
      toolWhitelist: ['update_node', 'get_node'],
      maxIterations: 4
    } satisfies SkillNodeUpdate;
    await viaStore('skill_set', 'skill', { useFor: 'Update a record' }, (s) =>
      s.updateSkillNode(ID, skillSet, viewer)
    );
    calls = [];
    const skillClear = { notFor: null, maxIterations: null } satisfies SkillNodeUpdate;
    await viaStore('skill_clear', 'skill', { useFor: 'Update a record', notFor: 'x' }, (s) =>
      s.updateSkillNode(ID, skillClear, viewer)
    );
    calls = [];
    const skillUseFor = { useFor: 'File and submit an expense report' } satisfies SkillNodeUpdate;
    await viaStore('skill_change_use_for', 'skill', { useFor: 'File an expense report' }, (s) =>
      s.updateSkillNode(ID, skillUseFor, viewer)
    );

    // --- database settings -----------------------------------------------------
    calls = [];
    const settingsSet = {
      requiredExtensions: ['contract-fixture'],
      captureEnabled: true,
      providers: [
        {
          id: '0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d',
          name: 'Local',
          base_url: 'http://127.0.0.1:1/v1',
          api_key: '',
          model: 'm',
          routing_ok: {}
        }
      ]
    } satisfies DatabaseSettingsNodeUpdate;
    await viaStore('database_settings_set', 'database-settings', {}, (s) =>
      s.updateDatabaseSettingsNode(ID, settingsSet, viewer)
    );
    calls = [];
    const settingsClear = {
      requiredExtensions: null,
      captureEnabled: null,
      providers: null
    } satisfies DatabaseSettingsNodeUpdate;
    await viaStore('database_settings_clear', 'database-settings', {}, (s) =>
      s.updateDatabaseSettingsNode(ID, settingsClear, viewer)
    );

    // --- calls that do not go through a typed update: the adapter's own -----------
    const { backendAdapter } = await import('$lib/services/backend-adapter');
    calls = [];
    await backendAdapter.updateNodeComparingSkills(ID, VERSION, { content: 'Expense Reports' });
    recorded.update_node_rename_comparing_skills = calls[0];

    calls = [];
    await backendAdapter.createNode({
      id: ID,
      nodeType: 'text',
      content: 'inserted-before-first',
      parentId: 'parent-1',
      insertPosition: { type: 'beginning' }
    });
    recorded.create_node_insert_beginning = calls[0];

    calls = [];
    await backendAdapter.createNode({ id: ID, nodeType: 'text', content: 'at the root' });
    recorded.create_node_root_defaults = calls[0];

    calls = [];
    await backendAdapter.moveNode(ID, VERSION, 'parent-2', { type: 'beginning' });
    recorded.move_node_insert_beginning = calls[0];

    calls = [];
    await backendAdapter.moveNode(ID, VERSION, null, null);
    recorded.move_node_to_root = calls[0];

    // --- compare with the committed fixture ---------------------------------------
    const sorted = Object.fromEntries(
      Object.entries(recorded).sort(([a], [b]) => a.localeCompare(b))
    );
    if (process.env.UPDATE_SEAM_WIRE_FIXTURES === '1') {
      writeFileSync(FIXTURE_PATH, JSON.stringify(sorted, null, 2) + '\n');
    }
    const committed = JSON.parse(readFileSync(FIXTURE_PATH, 'utf8'));
    expect(
      sorted,
      'the frontend now sends different JSON than app-lib/tests/fixtures/frontend-wire.json; ' +
        'regenerate it with UPDATE_SEAM_WIRE_FIXTURES=1 and run the Rust seam tests'
    ).toEqual(committed);
  });
});
