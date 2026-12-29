/**
 * RelationshipViewerModal — authoring a many-to-many edge from its inbound end.
 *
 * A task's `Blocked By` is the same stored edge as another task's `Blocks`, so
 * it is added and removed here with the endpoints transposed: the edge is
 * written `other —blocks→ this` under the declared forward name. An inbound
 * group that declares edge fields stays read-only — its values are authored
 * where the relationship is declared.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup, screen, fireEvent, waitFor, within } from '@testing-library/svelte';

import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

import RelationshipViewerModal from '$lib/components/relationships/relationship-viewer-modal.svelte';
import { backendAdapter } from '$lib/services/backend-adapter';
import type {
  RawNodeRelationships,
  RawRelationshipGroup
} from '$lib/services/relationship-grouping';
import type { Node } from '$lib/types';
import { buildNode } from '../helpers/builders';

function group(overrides: Partial<RawRelationshipGroup>): RawRelationshipGroup {
  return {
    relationshipName: 'blocks',
    direction: 'out',
    targetType: 'task',
    reverseName: 'blocked_by',
    sourceType: 'task',
    cardinality: 'many',
    farCardinality: 'many',
    required: null,
    edgeFields: null,
    description: null,
    related: [],
    count: 0,
    ...overrides
  };
}

function related(id: string, title: string) {
  return { id, nodeType: 'task', title, contentPreview: '', edgeProperties: {} };
}

function taskNode(id: string, title: string): Node {
  return buildNode({ id, nodeType: 'task', title, content: '' });
}

function payload(groups: RawRelationshipGroup[]): RawNodeRelationships {
  return { nodeId: 'task-a', nodeType: 'task', groups };
}

let getNodeRelationships: ReturnType<typeof vi.fn>;
let createRelationship: ReturnType<typeof vi.fn>;
let deleteRelationship: ReturnType<typeof vi.fn>;
let searchNodesByTitle: ReturnType<typeof vi.fn>;

beforeEach(() => {
  getNodeRelationships = vi.fn();
  createRelationship = vi.fn().mockResolvedValue({ replaced: [] });
  deleteRelationship = vi.fn().mockResolvedValue(undefined);
  searchNodesByTitle = vi.fn().mockResolvedValue([]);
  vi.spyOn(backendAdapter, 'getNodeRelationships').mockImplementation(
    getNodeRelationships as unknown as typeof backendAdapter.getNodeRelationships
  );
  vi.spyOn(backendAdapter, 'createRelationship').mockImplementation(
    createRelationship as unknown as typeof backendAdapter.createRelationship
  );
  vi.spyOn(backendAdapter, 'deleteRelationship').mockImplementation(
    deleteRelationship as unknown as typeof backendAdapter.deleteRelationship
  );
  vi.spyOn(backendAdapter, 'searchNodesByTitle').mockImplementation(
    searchNodesByTitle as unknown as typeof backendAdapter.searchNodesByTitle
  );
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('RelationshipViewerModal: inbound many-to-many', () => {
  it('offers an empty inbound group under + Add and writes the edge transposed', async () => {
    getNodeRelationships.mockResolvedValue(payload([group({}), group({ direction: 'in' })]));
    searchNodesByTitle.mockResolvedValue([taskNode('task-b', 'Ship API')]);
    render(RelationshipViewerModal, { props: { open: true, nodeId: 'task-a' } });

    await fireEvent.click(await screen.findByText('Add'));
    // Both ends of the many-to-many are offered.
    expect(await screen.findByRole('button', { name: /Blocks/ })).toBeTruthy();
    await fireEvent.click(screen.getByRole('button', { name: /Blocked By/ }));

    const input = await screen.findByPlaceholderText('Search task…');
    await fireEvent.input(input, { target: { value: 'ship' } });
    await waitFor(() => expect(searchNodesByTitle).toHaveBeenCalledWith('task', 'ship', 10));
    await fireEvent.click(await screen.findByText('Ship API'));

    // "task-a is blocked by task-b" is stored as `task-b —blocks→ task-a`.
    await waitFor(() =>
      expect(createRelationship).toHaveBeenCalledWith('task-b', 'blocks', 'task-a', undefined)
    );
  });

  it('removes a bare inbound edge with transposed arguments', async () => {
    getNodeRelationships.mockResolvedValue(
      payload([group({ direction: 'in', related: [related('task-b', 'Ship API')], count: 1 })])
    );
    render(RelationshipViewerModal, { props: { open: true, nodeId: 'task-a' } });

    // A bare inbound group is editable here, so it is not under the read-only heading.
    await screen.findByText('Ship API');
    expect(screen.queryByText('Incoming · read-only')).toBeNull();

    await fireEvent.click(screen.getByRole('button', { name: 'Remove Ship API' }));
    await waitFor(() =>
      expect(deleteRelationship).toHaveBeenCalledWith('task-b', 'blocks', 'task-a')
    );
  });

  it('keeps an inbound group with edge fields read-only: no remove, no add', async () => {
    getNodeRelationships.mockResolvedValue(
      payload([
        group({
          relationshipName: 'has_access_to',
          direction: 'in',
          targetType: 'person',
          sourceType: 'person',
          reverseName: 'members',
          edgeFields: [{ name: 'access', type: 'text' }],
          related: [{ ...related('person-sam', 'Sam Lee'), nodeType: 'person' }],
          count: 1
        })
      ])
    );
    render(RelationshipViewerModal, { props: { open: true, nodeId: 'task-a' } });

    const heading = await screen.findByText('Incoming · read-only');
    expect(within(heading.parentElement as HTMLElement).getByText('Members')).toBeTruthy();
    expect(await screen.findByText('Sam Lee')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Remove Sam Lee' })).toBeNull();
    expect(screen.queryByText('Add')).toBeNull();
  });
});

describe('RelationshipViewerModal: cardinality-one reassignment', () => {
  // `task-a` owns many tasks, but each task has ONE owner: linking a task that
  // already has an owner takes it from them (the daemon replaces, not rejects).
  const owns = group({ relationshipName: 'owns', farCardinality: 'one' });

  function candidateOwnedBy(holder: string | null) {
    getNodeRelationships.mockImplementation(async (id: string) =>
      id === 'task-b'
        ? {
            nodeId: 'task-b',
            nodeType: 'task',
            groups: [
              group({
                relationshipName: 'owns',
                direction: 'in',
                cardinality: 'one',
                farCardinality: 'many',
                related: holder ? [related('task-c', holder)] : [],
                count: holder ? 1 : 0
              })
            ]
          }
        : payload([owns])
    );
  }

  async function pickShipApi(relationshipLabel: RegExp) {
    searchNodesByTitle.mockResolvedValue([taskNode('task-b', 'Ship API')]);
    render(RelationshipViewerModal, { props: { open: true, nodeId: 'task-a' } });
    await fireEvent.click(await screen.findByText('Add'));
    await fireEvent.click(await screen.findByRole('button', { name: relationshipLabel }));
    const input = await screen.findByPlaceholderText('Search task…');
    await fireEvent.input(input, { target: { value: 'ship' } });
    await fireEvent.click(await screen.findByText('Ship API'));
  }

  it('asks before taking a target from its current holder, and writes nothing on decline', async () => {
    candidateOwnedBy('Old Owner');
    const confirm = vi.spyOn(window, 'confirm').mockReturnValue(false);

    await pickShipApi(/Owns/);

    await waitFor(() => expect(confirm).toHaveBeenCalled());
    expect(confirm.mock.calls[0][0]).toContain('"Old Owner"');
    expect(createRelationship).not.toHaveBeenCalled();
  });

  it('writes the edge once the reassignment is confirmed', async () => {
    candidateOwnedBy('Old Owner');
    vi.spyOn(window, 'confirm').mockReturnValue(true);

    await pickShipApi(/Owns/);

    await waitFor(() =>
      expect(createRelationship).toHaveBeenCalledWith('task-a', 'owns', 'task-b', undefined)
    );
  });

  it('does not ask when the target has no current holder', async () => {
    candidateOwnedBy(null);
    const confirm = vi.spyOn(window, 'confirm');

    await pickShipApi(/Owns/);

    await waitFor(() => expect(createRelationship).toHaveBeenCalled());
    expect(confirm).not.toHaveBeenCalled();
  });

  it('never looks the target up when its end is many', async () => {
    getNodeRelationships.mockResolvedValue(payload([group({})]));

    await pickShipApi(/Blocks/);

    await waitFor(() => expect(createRelationship).toHaveBeenCalled());
    expect(getNodeRelationships).not.toHaveBeenCalledWith('task-b');
  });
});

describe('RelationshipViewerModal: rail selection', () => {
  it('selects the first populated relationship, keeps the user choice, and falls back when it leaves the rail', async () => {
    const blocks = group({ related: [related('task-b', 'Ship API')], count: 1 });
    const dependsOn = group({
      relationshipName: 'depends_on',
      reverseName: 'dependency_of',
      related: [related('task-c', 'Write docs')],
      count: 1
    });
    getNodeRelationships.mockResolvedValue(payload([blocks, dependsOn]));
    render(RelationshipViewerModal, { props: { open: true, nodeId: 'task-a' } });

    await screen.findByText('Ship API');
    const active = () =>
      Array.from(document.querySelectorAll('[aria-current="true"]')).map((el) => el.textContent);
    expect(active()).toHaveLength(1);
    expect(active()[0]).toMatch(/Blocks/i);

    const railItems = Array.from(document.querySelectorAll('.rail-item'));
    const second = railItems.find((el) => /Depends/i.test(el.textContent ?? '')) as HTMLElement;
    await fireEvent.click(second);
    await screen.findByText('Write docs');
    expect(active()[0]).toMatch(/Depends/i);

    // Its last edge goes away: the selection falls back to the remaining entry.
    getNodeRelationships.mockResolvedValue(
      payload([blocks, { ...dependsOn, related: [], count: 0 }])
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Remove Write docs' }));
    await waitFor(() => expect(active()[0]).toMatch(/Blocks/i));
  });
});

describe('RelationshipViewerModal: a reload closes rows whose edge is gone', () => {
  it('a row that leaves the view and comes back is collapsed', async () => {
    const person = (id: string, title: string) => ({
      ...related(id, title),
      nodeType: 'person',
      edgeProperties: { access: 'read' }
    });
    const access = (rows: ReturnType<typeof person>[]) =>
      group({
        relationshipName: 'has_access_to',
        targetType: 'person',
        reverseName: 'members',
        edgeFields: [{ name: 'access', type: 'text' }],
        related: rows,
        count: rows.length
      });
    getNodeRelationships.mockResolvedValueOnce(
      payload([access([person('p-sam', 'Sam Lee'), person('p-kim', 'Kim Wu')])])
    );
    render(RelationshipViewerModal, { props: { open: true, nodeId: 'task-a' } });

    await fireEvent.click(await screen.findByRole('button', { name: 'Expand Sam Lee' }));
    expect(screen.getByRole('button', { name: 'Collapse Sam Lee' })).toBeTruthy();

    // Sam is gone from the next view, and back in the one after it.
    getNodeRelationships.mockResolvedValueOnce(payload([access([person('p-pat', 'Pat Roe')])]));
    await fireEvent.click(screen.getByRole('button', { name: 'Remove Kim Wu' }));
    await screen.findByText('Pat Roe');
    expect(screen.queryByText('Sam Lee')).toBeNull();

    getNodeRelationships.mockResolvedValueOnce(payload([access([person('p-sam', 'Sam Lee')])]));
    await fireEvent.click(screen.getByRole('button', { name: 'Remove Pat Roe' }));
    expect(await screen.findByRole('button', { name: 'Expand Sam Lee' })).toBeTruthy();
  });
});

describe('RelationshipViewerModal: a reload closes a target picker whose relationship is gone', () => {
  it('does not reopen the picker when the relationship comes back', async () => {
    const dependsOn = group({
      relationshipName: 'depends_on',
      reverseName: 'dependency_of',
      related: [related('task-c', 'Write docs')],
      count: 1
    });
    const blocks = group({});
    getNodeRelationships.mockResolvedValueOnce(payload([dependsOn, blocks]));
    render(RelationshipViewerModal, { props: { open: true, nodeId: 'task-a' } });

    await fireEvent.click(await screen.findByText('Add'));
    await fireEvent.click(await screen.findByRole('button', { name: /Blocks/ }));
    expect(await screen.findByPlaceholderText('Search task…')).toBeTruthy();

    // The next view no longer declares the relationship, then a later one does again.
    getNodeRelationships.mockResolvedValueOnce(payload([dependsOn]));
    await fireEvent.click(screen.getByRole('button', { name: 'Remove Write docs' }));
    await waitFor(() => expect(screen.queryByPlaceholderText('Search task…')).toBeNull());

    getNodeRelationships.mockResolvedValueOnce(
      payload([{ ...dependsOn, related: [], count: 0 }, blocks])
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Remove Write docs' }));
    await waitFor(() => expect(getNodeRelationships).toHaveBeenCalledTimes(3));
    expect(screen.queryByPlaceholderText('Search task…')).toBeNull();
  });
});
