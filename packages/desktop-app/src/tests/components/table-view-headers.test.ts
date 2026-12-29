/**
 * TableView column headers — friendly_name is the sole label source.
 *
 * Regression coverage for the friendly_name/description split (schema
 * property naming): headers must read `friendlyName` unconditionally, never
 * `description` (now LLM-facing prose) and never a name-derived regex label.
 * The person schema is the concrete acceptance-criteria example — its fields
 * carry deliberately verbose `description` text that must NOT leak into the
 * column header.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';

import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

import TableView from '$lib/components/query/table-view.svelte';
import { buildSchemaField, buildSchemaNode } from '../helpers/builders';

afterEach(() => {
  cleanup();
});

describe('TableView column headers', () => {
  it('reads friendlyName, not description, for the person schema (First name / Last name / Email)', () => {
    const schema = buildSchemaNode({
      nodeType: 'schema' as const,
      lifecycleStatus: 'active' as const,
      id: 'person',
      content: 'Person',
      isCore: true,
      fields: [
        buildSchemaField({
          name: 'first_name',
          friendlyName: 'First name',
          type: 'text',
          description: 'First name; optional — a person may exist before a name is set'
        }),
        buildSchemaField({
          name: 'last_name',
          friendlyName: 'Last name',
          type: 'text',
          description: 'Last name; optional — a person may exist before a name is set'
        }),
        buildSchemaField({
          name: 'email',
          friendlyName: 'Email',
          type: 'text',
          description: 'Email address (optional)'
        })
      ]
    });

    const { getByText, queryByText } = render(TableView, {
      props: { nodeIds: [], schema, fieldSchemaMap: new Map(), onRowClick: vi.fn() }
    });

    expect(getByText('First name')).toBeTruthy();
    expect(getByText('Last name')).toBeTruthy();
    expect(getByText('Email')).toBeTruthy();
    // The verbose description prose must never leak into a header.
    expect(queryByText(/a person may exist before a name is set/)).toBeNull();
    expect(queryByText(/Email address \(optional\)/)).toBeNull();
  });

  it('reads friendlyName for task-shaped fields unchanged from their prior label text', () => {
    const schema = buildSchemaNode({
      nodeType: 'schema' as const,
      lifecycleStatus: 'active' as const,
      id: 'person',
      content: 'Person',
      isCore: true,
      fields: [
        buildSchemaField({
          name: 'status',
          friendlyName: 'Status',
          type: 'enum',
          description: 'Current workflow state of the task: open, in_progress, done, or cancelled.'
        }),
        buildSchemaField({
          name: 'due_date',
          friendlyName: 'Due date',
          type: 'date',
          description: 'Date by which the task should be completed.'
        })
      ]
    });

    const { getByText } = render(TableView, {
      props: { nodeIds: [], schema, fieldSchemaMap: new Map(), onRowClick: vi.fn() }
    });

    expect(getByText('Status')).toBeTruthy();
    expect(getByText('Due date')).toBeTruthy();
  });
});
