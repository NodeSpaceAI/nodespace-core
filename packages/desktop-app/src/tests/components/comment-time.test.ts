import { describe, it, expect } from 'vitest';
import {
  initialsOf,
  relativeCommentTime
} from '$lib/components/comments/comment-time';

const NOW = new Date('2026-12-08T12:00:00Z');
const ago = (ms: number) => new Date(NOW.getTime() - ms).toISOString();
const MIN = 60_000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;

describe('relativeCommentTime', () => {
  it.each([
    [10_000, 'just now'],
    [5 * MIN, '5m ago'],
    [3 * HOUR, '3h ago'],
    [DAY + HOUR, 'yesterday'],
    [4 * DAY, '4 days ago']
  ])('shows %i ms ago as %s', (elapsed, expected) => {
    expect(relativeCommentTime(ago(elapsed), NOW)).toBe(expected);
  });

  it('shows a date past a month as the date', () => {
    expect(relativeCommentTime(ago(90 * DAY), NOW)).not.toContain('ago');
  });

  it('shows an unreadable time as written', () => {
    expect(relativeCommentTime('not a time', NOW)).toBe('not a time');
  });
});

describe('initialsOf', () => {
  it('takes up to two initials', () => {
    expect(initialsOf('Ada  Lovelace King')).toBe('AL');
    expect(initialsOf('ada')).toBe('A');
  });
});
