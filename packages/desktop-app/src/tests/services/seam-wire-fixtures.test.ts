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
  DecisionNodeUpdate,
  IssueNodeUpdate,
  Node,
  PersonNodeUpdate,
  PlayNodeUpdate,
  ProjectNodeUpdate,
  QueryNodeUpdate,
  SkillNodeUpdate,
  SoftwareProjectNodeUpdate,
  SpecNodeUpdate,
  TaskNodeUpdate
} from '$lib/types';
import { buildNode } from '../helpers/builders';

// Relative to this file, so it does not depend on where vitest is started from.
const FIXTURE_PATH = resolve(__dirname, '../../../app-lib/tests/fixtures/frontend-wire.json');

/** Stand-ins for the ids and versions the seam test replaces with real ones. */
const ID = 'node-1';
const VERSION = 1;

type Captured = { command: string; args: Record<string, unknown> };

function nodeOf(nodeType: string, typed: Record<string, unknown> = {}): Node {
  return buildNode({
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
  });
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
  const link = { title: 'PR 7', url: 'https://example.com/pull/7' };

  /**
   * Every typed update the store sends. A `set` case sets every field of its
   * type that the form can set; a `clear` case clears every field that the form
   * can clear, so a seam test can check that each one is cleared.
   */
  const typedCases: Array<{
    name: string;
    nodeType: string;
    initial: Record<string, unknown>;
    send: (store: import('$lib/services/shared-node-store.svelte').SharedNodeStore) => void;
  }> = [
    {
      name: 'task_set',
      nodeType: 'task',
      initial: { status: 'open' },
      send: (s) =>
        s.updateTaskNode(
          ID,
          {
            priority: 'high',
            status: 'in_progress',
            dueDate: '2026-12-24',
            startedAt: '2026-12-01',
            completedAt: '2026-12-20'
          } satisfies TaskNodeUpdate,
          viewer
        )
    },
    {
      name: 'task_clear',
      nodeType: 'task',
      initial: { status: 'open', priority: 'high', dueDate: '2026-12-24' },
      send: (s) =>
        s.updateTaskNode(
          ID,
          {
            priority: null,
            dueDate: null,
            startedAt: null,
            completedAt: null
          } satisfies TaskNodeUpdate,
          viewer
        )
    },
    {
      name: 'issue_set',
      nodeType: 'issue',
      initial: { status: 'open' },
      send: (s) =>
        s.updateIssueNode(
          ID,
          {
            status: 'in_review',
            priority: 'high',
            dueDate: '2026-12-24',
            startedAt: '2026-12-01',
            completedAt: '2026-12-20',
            pullRequest: link,
            commits: [link]
          } satisfies IssueNodeUpdate,
          viewer
        )
    },
    {
      name: 'issue_clear',
      nodeType: 'issue',
      initial: { status: 'open', pullRequest: link },
      send: (s) =>
        s.updateIssueNode(
          ID,
          {
            priority: null,
            dueDate: null,
            startedAt: null,
            completedAt: null,
            pullRequest: null,
            commits: null
          } satisfies IssueNodeUpdate,
          viewer
        )
    },
    {
      name: 'project_set',
      nodeType: 'project',
      initial: { status: 'planning' },
      send: (s) =>
        s.updateProjectNode(
          ID,
          {
            status: 'active',
            priority: 'high',
            startDate: '2026-12-01',
            endDate: '2026-12-31'
          } satisfies ProjectNodeUpdate,
          viewer
        )
    },
    {
      name: 'project_clear',
      nodeType: 'project',
      initial: { status: 'planning', priority: 'high' },
      send: (s) =>
        s.updateProjectNode(
          ID,
          { priority: null, startDate: null, endDate: null } satisfies ProjectNodeUpdate,
          viewer
        )
    },
    {
      name: 'software_project_set',
      nodeType: 'software-project',
      initial: { status: 'planning' },
      send: (s) =>
        s.updateSoftwareProjectNode(
          ID,
          {
            status: 'active',
            priority: 'high',
            startDate: '2026-12-01',
            endDate: '2026-12-31',
            repository: { title: 'apollo', url: 'https://example.com/apollo' },
            checkoutPath: '/work/apollo'
          } satisfies SoftwareProjectNodeUpdate,
          viewer
        )
    },
    {
      name: 'software_project_clear',
      nodeType: 'software-project',
      initial: { status: 'planning', checkoutPath: '/work/apollo' },
      send: (s) =>
        s.updateSoftwareProjectNode(
          ID,
          {
            priority: null,
            startDate: null,
            endDate: null,
            repository: null,
            checkoutPath: null
          } satisfies SoftwareProjectNodeUpdate,
          viewer
        )
    },
    {
      name: 'spec_set',
      nodeType: 'spec',
      initial: {},
      send: (s) =>
        s.updateSpecNode(
          ID,
          {
            objective: 'Ship it',
            boundaries: 'Do not touch the gate'
          } satisfies SpecNodeUpdate,
          viewer
        )
    },
    {
      // A status that differs from the one a new spec starts with.
      name: 'spec_supersede',
      nodeType: 'spec',
      initial: {},
      send: (s) =>
        s.updateSpecNode(ID, { specStatus: 'superseded' } satisfies SpecNodeUpdate, viewer)
    },
    {
      name: 'spec_clear',
      nodeType: 'spec',
      initial: { objective: 'Ship it' },
      send: (s) =>
        s.updateSpecNode(
          ID,
          { objective: null, boundaries: null } satisfies SpecNodeUpdate,
          viewer
        )
    },
    {
      name: 'decision_set',
      nodeType: 'decision',
      initial: { decisionStatus: 'proposed' },
      send: (s) =>
        s.updateDecisionNode(
          ID,
          { decisionStatus: 'superseded' } satisfies DecisionNodeUpdate,
          viewer
        )
    },
    {
      name: 'person_set',
      nodeType: 'person',
      initial: { firstName: 'Ada' },
      send: (s) =>
        s.updatePersonNode(
          ID,
          {
            firstName: 'Ada',
            lastName: 'Lovelace',
            email: 'ada@example.com'
          } satisfies PersonNodeUpdate,
          viewer
        )
    },
    {
      name: 'person_clear',
      nodeType: 'person',
      initial: { firstName: 'Ada', lastName: 'L', email: 'a@b.c' },
      send: (s) =>
        s.updatePersonNode(
          ID,
          { firstName: null, lastName: null, email: null } satisfies PersonNodeUpdate,
          viewer
        )
    },
    {
      name: 'query_set',
      nodeType: 'query',
      initial: { targetType: 'task', filters: [] },
      send: (s) =>
        s.updateQueryNode(
          ID,
          {
            targetType: 'issue',
            generatedBy: 'ai',
            filters: [
              { type: 'property', operator: 'equals', property: 'status', value: 'open' }
            ],
            sorting: [{ field: 'status', direction: 'asc' }],
            limit: 25,
            generatorContext: 'made by hand',
            viewConfig: { lastView: 'kanban', kanban: { groupBy: 'status' } }
          } as QueryNodeUpdate,
          viewer
        )
    },
    {
      name: 'query_clear',
      nodeType: 'query',
      initial: { targetType: 'task', filters: [] },
      send: (s) =>
        s.updateQueryNode(
          ID,
          {
            sorting: null,
            limit: null,
            generatorContext: null,
            viewConfig: null
          } satisfies QueryNodeUpdate,
          viewer
        )
    },
    {
      name: 'play_set',
      nodeType: 'play',
      initial: { rules: [] },
      send: (s) =>
        s.updatePlayNode(
          ID,
          {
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
            description: 'Greets new tasks',
            enabled: false
          } as PlayNodeUpdate,
          viewer
        )
    },
    {
      name: 'play_clear',
      nodeType: 'play',
      initial: { rules: [] },
      send: (s) =>
        s.updatePlayNode(ID, { description: null } satisfies PlayNodeUpdate, viewer)
    },
    {
      name: 'collection_set',
      nodeType: 'collection',
      initial: {},
      send: (s) =>
        s.updateCollectionNode(
          ID,
          { description: 'Accounts we bill' } satisfies CollectionNodeUpdate,
          viewer
        )
    },
    {
      name: 'collection_clear',
      nodeType: 'collection',
      initial: { description: 'x' },
      send: (s) =>
        s.updateCollectionNode(ID, { description: null } satisfies CollectionNodeUpdate, viewer)
    },
    // The store decides compareSkills from what changed.
    {
      name: 'skill_set',
      nodeType: 'skill',
      initial: { useFor: 'Update a record' },
      send: (s) =>
        s.updateSkillNode(
          ID,
          {
            toolWhitelist: ['update_node', 'get_node'],
            maxIterations: 4,
            role: 'procedure'
          } satisfies SkillNodeUpdate,
          viewer
        )
    },
    {
      name: 'skill_clear',
      nodeType: 'skill',
      initial: { useFor: 'Update a record', notFor: 'x' },
      send: (s) =>
        s.updateSkillNode(
          ID,
          { notFor: null, maxIterations: null } satisfies SkillNodeUpdate,
          viewer
        )
    },
    {
      name: 'skill_change_use_for',
      nodeType: 'skill',
      initial: { useFor: 'File an expense report' },
      send: (s) =>
        s.updateSkillNode(
          ID,
          { useFor: 'File and submit an expense report' } satisfies SkillNodeUpdate,
          viewer
        )
    },
    {
      name: 'database_settings_set',
      nodeType: 'database-settings',
      initial: {},
      send: (s) =>
        s.updateDatabaseSettingsNode(
          ID,
          {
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
          } satisfies DatabaseSettingsNodeUpdate,
          viewer
        )
    },
    {
      name: 'database_settings_clear',
      nodeType: 'database-settings',
      initial: {},
      send: (s) =>
        s.updateDatabaseSettingsNode(
          ID,
          {
            requiredExtensions: null,
            captureEnabled: null,
            providers: null
          } satisfies DatabaseSettingsNodeUpdate,
          viewer
        )
    }
  ];

  it('records every case', async () => {
    for (const c of typedCases) {
      calls = [];
      await viaStore(c.name, c.nodeType, c.initial, c.send);
    }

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
