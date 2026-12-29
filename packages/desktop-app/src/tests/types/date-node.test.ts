/**
 * Tests for the date id check.
 *
 * Date nodes have deterministic ids in YYYY-MM-DD format. The app uses
 * `isValidDateId` to decide whether an id names a date (wikilinks, restored
 * tabs and the node store's virtual date nodes).
 */

import { describe, it, expect } from 'vitest';
import { isValidDateId } from '$lib/types/date-node';

describe('isValidDateId', () => {
  it('accepts valid date IDs', () => {
    expect(isValidDateId('2025-01-15')).toBe(true);
    expect(isValidDateId('2025-06-15')).toBe(true);
    expect(isValidDateId('2026-03-14')).toBe(true);
    expect(isValidDateId('2024-02-29')).toBe(true); // Leap year
    expect(isValidDateId('2024-12-31')).toBe(true);
  });

  it('rejects malformed date strings', () => {
    expect(isValidDateId('2025-1-15')).toBe(false); // Single digit month
    expect(isValidDateId('2025-01-5')).toBe(false); // Single digit day
    expect(isValidDateId('25-01-15')).toBe(false); // Two digit year
    expect(isValidDateId('2025/01/15')).toBe(false); // Wrong separator
    expect(isValidDateId('15-01-2025')).toBe(false); // Wrong order
    expect(isValidDateId('2025-01-15T00:00:00')).toBe(false); // With time component
  });

  it('rejects invalid dates', () => {
    expect(isValidDateId('2025-02-30')).toBe(false); // February 30th
    expect(isValidDateId('2025-13-01')).toBe(false); // Month 13
    expect(isValidDateId('2025-00-01')).toBe(false); // Month 0
    expect(isValidDateId('2025-01-00')).toBe(false); // Day 0
    expect(isValidDateId('2025-01-32')).toBe(false); // Day 32
    expect(isValidDateId('2023-02-29')).toBe(false); // Non-leap year Feb 29
  });

  it('rejects completely invalid strings', () => {
    expect(isValidDateId('')).toBe(false);
    expect(isValidDateId('not-a-date')).toBe(false);
    expect(isValidDateId('2025-01-15-extra')).toBe(false);
    expect(isValidDateId('123')).toBe(false);
  });
});
