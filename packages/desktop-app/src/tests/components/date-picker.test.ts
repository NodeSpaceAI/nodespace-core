/**
 * Date references typed with "@" in a node: the autocomplete offers Today, Tomorrow,
 * Yesterday and "Select date…", filtered by what is typed; choosing a shortcut inserts a
 * link to that local calendar day (no database node is created), and "Select date…" opens
 * the calendar dialog. Mounts the real BaseNode inside its service context and types into
 * its textarea.
 */
import { describe, it, expect, afterEach, beforeAll, afterAll, vi } from 'vitest';
import { render, cleanup, fireEvent, waitFor } from '@testing-library/svelte';
import { tick } from 'svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import BaseNodeInServices from '../fixtures/base-node-in-services.svelte';
import { focusManager } from '$lib/services/focus-manager.svelte';
import { DEFAULT_PANE_ID } from '$lib/stores/navigation.svelte';

const NODE_ID = 'date-node';

/** Mounts an editing node and types "@<query>" into it. */
async function typeMention(query: string) {
  focusManager.focusNode(NODE_ID, DEFAULT_PANE_ID);
  const result = render(BaseNodeInServices, { props: { nodeId: NODE_ID, content: '' } });
  await tick();
  const textarea = await waitFor(() => {
    const el = document.getElementById(`textarea__${DEFAULT_PANE_ID}__${NODE_ID}`);
    if (!el) throw new Error('editing textarea not rendered');
    return el as HTMLTextAreaElement;
  });
  const text = `@${query}`;
  textarea.value = text;
  textarea.selectionStart = text.length;
  textarea.selectionEnd = text.length;
  textarea.dispatchEvent(new Event('input', { bubbles: true }));
  await tick();
  return { ...result, textarea };
}

function titles(options: HTMLElement[]): string[] {
  return options.map((o) => o.textContent?.trim() ?? '');
}

async function choose(option: HTMLElement): Promise<void> {
  await fireEvent.mouseDown(option);
  await tick();
}

describe('date references in the @ autocomplete', () => {
  // A zone west of Greenwich: a date read as UTC midnight lands on the previous local day
  // there, so a wrong parse of the chosen day shows up whatever the machine's own zone is.
  let originalTz: string | undefined;
  beforeAll(() => {
    originalTz = process.env.TZ;
    process.env.TZ = 'America/Los_Angeles';
  });
  afterAll(() => {
    if (originalTz === undefined) delete process.env.TZ;
    else process.env.TZ = originalTz;
  });

  afterEach(() => {
    vi.useRealTimers();
    cleanup();
    focusManager.clearEditing();
    document.body.innerHTML = '';
  });

  describe('which shortcuts are offered', () => {
    it('offers all four with nothing typed after the @', async () => {
      const { findAllByRole } = await typeMention('');
      expect(titles(await findAllByRole('option'))).toEqual([
        'Today',
        'Tomorrow',
        'Yesterday',
        'Select date...'
      ]);
    });

    it('filters by what is typed, ignoring case', async () => {
      const { findAllByRole } = await typeMention('TOM');
      expect(titles(await findAllByRole('option'))).toEqual(['Tomorrow']);
    });

    it.each([
      ['tod', 'Today'],
      ['yes', 'Yesterday'],
      ['sel', 'Select date...']
    ])('"%s" leaves only %s', async (query, title) => {
      const { findAllByRole } = await typeMention(query);
      expect(titles(await findAllByRole('option'))).toEqual([title]);
    });

    it('offers no date shortcut for text that matches none', async () => {
      const { queryAllByRole, getByRole } = await typeMention('xyz');
      await waitFor(() => expect(getByRole('listbox')).toBeTruthy());
      expect(queryAllByRole('option')).toHaveLength(0);
    });
  });

  describe('choosing a shortcut inserts a link to that local day', () => {
    it.each([
      ['Today', '2025-10-15 12:00', '2025-10-15'],
      ['Tomorrow', '2025-10-15 12:00', '2025-10-16'],
      ['Yesterday', '2025-10-15 12:00', '2025-10-14'],
      // Just after midnight and late evening must not slip to another day through a UTC
      // conversion.
      ['Today', '2025-06-15 00:30', '2025-06-15'],
      ['Today', '2025-06-15 23:30', '2025-06-15'],
      // Month, year and leap-day boundaries.
      ['Tomorrow', '2025-01-31 12:00', '2025-02-01'],
      ['Yesterday', '2025-02-01 12:00', '2025-01-31'],
      ['Tomorrow', '2025-12-31 12:00', '2026-01-01'],
      ['Yesterday', '2024-03-01 12:00', '2024-02-29']
    ])('%s on %s links %s', async (title, now, expected) => {
      const [date, time] = now.split(' ');
      const [y, m, d] = date.split('-').map(Number);
      const [hh, mm] = time.split(':').map(Number);
      vi.useFakeTimers({ toFake: ['Date'] });
      vi.setSystemTime(new Date(y, m - 1, d, hh, mm));

      const { findAllByRole, textarea } = await typeMention('');
      const option = (await findAllByRole('option')).find((o) => o.textContent?.trim() === title);
      await choose(option as HTMLElement);

      await waitFor(() => expect(textarea.value).toContain('nodespace://'));
      expect(textarea.value).toContain(`](nodespace://${expected})`);
    });

    it('closes the autocomplete after choosing', async () => {
      const { findAllByRole, queryAllByRole } = await typeMention('');
      const options = await findAllByRole('option');
      await choose(options[0]);
      await waitFor(() => expect(queryAllByRole('option')).toHaveLength(0));
    });
  });

  describe('Select date…', () => {
    it('opens the calendar dialog without inserting anything', async () => {
      const { findAllByRole, findByRole, textarea } = await typeMention('sel');
      const [option] = await findAllByRole('option');

      await choose(option);

      const dialog = await findByRole('dialog');
      expect(dialog.getAttribute('aria-modal')).toBe('true');
      expect(dialog.getAttribute('aria-label')).toBe(
        'Date picker. Use arrow keys to navigate, Enter to select, Escape to close'
      );
      expect(textarea.value).not.toContain('nodespace://');
    });
  });
});
