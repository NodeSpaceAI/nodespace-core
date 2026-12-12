/**
 * Tests that frontend node creation helpers read the clock once and use that
 * single timestamp for both createdAt and modifiedAt.
 */

import { afterEach, describe, expect, it, vi } from 'vitest';
import type { NodeEnvelope } from '$lib/types/node';
import { DateNodeHelpers } from '$lib/types/date-node';
import { HeaderNodeHelpers } from '$lib/types/header-node';
import { OrderedListNodeHelpers } from '$lib/types/ordered-list-node';
import { QuoteBlockNodeHelpers } from '$lib/types/quote-block-node';
import { TaskNodeHelpers } from '$lib/types/task-node';
import { TextNodeHelpers } from '$lib/types/text-node';

function stubAdvancingClock(startIso: string): {
  initialIso: string;
  getReads: () => number;
} {
  const RealDate = globalThis.Date;
  const startMs = RealDate.parse(startIso);
  let nextMs = startMs;
  let reads = 0;

  class AdvancingDate extends RealDate {
    constructor();
    constructor(value: number | string | Date);
    constructor(
      year: number,
      monthIndex: number,
      date?: number,
      hours?: number,
      minutes?: number,
      seconds?: number,
      ms?: number
    );
    constructor(
      ...args:
        | []
        | [number | string | Date]
        | [number, number, number?, number?, number?, number?, number?]
    ) {
      if (args.length === 0) {
        super(nextMs);
        nextMs += 1;
        reads += 1;
      } else if (args.length === 1) {
        super(args[0]);
      } else {
        super(
          args[0],
          args[1],
          args[2] ?? 1,
          args[3] ?? 0,
          args[4] ?? 0,
          args[5] ?? 0,
          args[6] ?? 0
        );
      }
    }

    static override now(): number {
      const value = nextMs;
      nextMs += 1;
      reads += 1;
      return value;
    }
  }

  vi.stubGlobal('Date', AdvancingDate);

  return {
    initialIso: new RealDate(startMs).toISOString(),
    getReads: () => reads
  };
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('Node creation helpers read the clock once', () => {
  const cases: Array<{ name: string; create: () => NodeEnvelope }> = [
    {
      name: 'TextNodeHelpers.createTextNode',
      create: () => TextNodeHelpers.createTextNode('Hello')
    },
    {
      name: 'HeaderNodeHelpers.createHeaderNode',
      create: () => HeaderNodeHelpers.createHeaderNode('Heading', 2)
    },
    {
      name: 'OrderedListNodeHelpers.createOrderedListItem',
      create: () => OrderedListNodeHelpers.createOrderedListItem('1. First item')
    },
    {
      name: 'QuoteBlockNodeHelpers.createQuoteBlock',
      create: () => QuoteBlockNodeHelpers.createQuoteBlock('> A quote')
    },
    {
      name: 'TaskNodeHelpers.createTaskNode',
      create: () => TaskNodeHelpers.createTaskNode('Ship fix')
    },
    {
      name: 'DateNodeHelpers.createTodayNode',
      create: () => DateNodeHelpers.createTodayNode()
    },
    {
      name: 'DateNodeHelpers.createDateNode',
      create: () => DateNodeHelpers.createDateNode('2026-01-01')
    }
  ];

  it.each(cases)('$name stamps equal createdAt and modifiedAt from one clock read', ({ create }) => {
    const clock = stubAdvancingClock('2026-01-01T12:00:00.000Z');

    const node = create();

    expect(node.modifiedAt).toBe(node.createdAt);
    expect(node.createdAt).toBe(clock.initialIso);
    expect(clock.getReads()).toBe(1);
  });

  it('DateNodeHelpers.createTodayNode derives id and timestamps from the same clock read across midnight', () => {
    const clock = stubAdvancingClock('2026-01-01T23:59:59.999Z');

    const node = DateNodeHelpers.createTodayNode();

    expect(node.id).toBe('2026-01-01');
    expect(node.createdAt).toBe(clock.initialIso);
    expect(node.modifiedAt).toBe(clock.initialIso);
    expect(clock.getReads()).toBe(1);
  });
});
