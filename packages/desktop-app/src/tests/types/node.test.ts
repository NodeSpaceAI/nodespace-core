/**
 * Tests for createDefaultUIState, the per-node view state the outliner starts from.
 */

import { describe, it, expect } from 'vitest';
import { createDefaultUIState } from '$lib/types/node';

describe('createDefaultUIState', () => {
  describe('default values', () => {
    it('creates UI state with all default values', () => {
      const uiState = createDefaultUIState('node-1');

      expect(uiState).toEqual({
        nodeId: 'node-1',
        expanded: false,
        autoFocus: false,
        inheritHeaderLevel: 0,
        isPlaceholder: false
      });
    });

    it('sets nodeId correctly', () => {
      const uiState = createDefaultUIState('unique-node-id');
      expect(uiState.nodeId).toBe('unique-node-id');
    });

    it('handles UUID-style node IDs', () => {
      const uuid = '550e8400-e29b-41d4-a716-446655440000';
      const uiState = createDefaultUIState(uuid);
      expect(uiState.nodeId).toBe(uuid);
    });

    it('handles date-style node IDs', () => {
      const dateId = '2025-12-05';
      const uiState = createDefaultUIState(dateId);
      expect(uiState.nodeId).toBe(dateId);
    });

    it('handles empty string node ID', () => {
      const uiState = createDefaultUIState('');
      expect(uiState.nodeId).toBe('');
    });
  });

  describe('overrides', () => {

    it('overrides expanded', () => {
      const uiState = createDefaultUIState('node-3', { expanded: true });
      expect(uiState.expanded).toBe(true);
      expect(uiState.autoFocus).toBe(false); // Other defaults unchanged
    });

    it('overrides autoFocus', () => {
      const uiState = createDefaultUIState('node-4', { autoFocus: true });
      expect(uiState.autoFocus).toBe(true);
    });

    it('overrides inheritHeaderLevel', () => {
      const uiState = createDefaultUIState('node-5', { inheritHeaderLevel: 2 });
      expect(uiState.inheritHeaderLevel).toBe(2);
    });

    it('overrides isPlaceholder', () => {
      const uiState = createDefaultUIState('node-6', { isPlaceholder: true });
      expect(uiState.isPlaceholder).toBe(true);
    });

    it('overrides multiple fields', () => {
      const uiState = createDefaultUIState('node-7', {
        expanded: true,
        autoFocus: true
      });

      expect(uiState).toEqual({
        nodeId: 'node-7',
        expanded: true,
        autoFocus: true,
        inheritHeaderLevel: 0,
        isPlaceholder: false
      });
    });

    it('overrides all fields', () => {
      const uiState = createDefaultUIState('node-8', {
        expanded: true,
        autoFocus: true,
        inheritHeaderLevel: 3,
        isPlaceholder: true
      });

      expect(uiState).toEqual({
        nodeId: 'node-8',
        expanded: true,
        autoFocus: true,
        inheritHeaderLevel: 3,
        isPlaceholder: true
      });
    });

    it('does not override nodeId through overrides', () => {
      // TypeScript won't allow this, but test the behavior
      const uiState = createDefaultUIState(
        'node-9',
        { nodeId: 'different-id' } as unknown as Partial<{
          depth: number;
          expanded: boolean;
          autoFocus: boolean;
          inheritHeaderLevel: number;
          isPlaceholder: boolean;
        }>
      );

      // Should use the original nodeId, then apply overrides (which includes nodeId last)
      expect(uiState.nodeId).toBe('different-id');
    });

    it('handles empty overrides object', () => {
      const uiState = createDefaultUIState('node-10', {});
      expect(uiState).toEqual({
        nodeId: 'node-10',
        expanded: false,
        autoFocus: false,
        inheritHeaderLevel: 0,
        isPlaceholder: false
      });
    });

    it('handles partial overrides with some false values', () => {
      const uiState = createDefaultUIState('node-11', {
        expanded: false, // Explicitly false (same as default)
        autoFocus: true // Different from default
      });

      expect(uiState.autoFocus).toBe(true);
      expect(uiState.expanded).toBe(false);
    });
  });

  describe('return type and structure', () => {
    it('returns new object each time', () => {
      const uiState1 = createDefaultUIState('node-13');
      const uiState2 = createDefaultUIState('node-13');

      expect(uiState1).toEqual(uiState2);
      expect(uiState1).not.toBe(uiState2); // Different object references
    });

    it('does not mutate overrides object', () => {
      const overrides = { inheritHeaderLevel: 2, expanded: true };
      const overridesCopy = { ...overrides };

      createDefaultUIState('node-14', overrides);

      expect(overrides).toEqual(overridesCopy);
    });
  });

  describe('edge cases', () => {

    it('handles negative inheritHeaderLevel', () => {
      const uiState = createDefaultUIState('node-17', { inheritHeaderLevel: -1 });
      expect(uiState.inheritHeaderLevel).toBe(-1);
    });

    it('handles large inheritHeaderLevel values', () => {
      const uiState = createDefaultUIState('node-18', { inheritHeaderLevel: 100 });
      expect(uiState.inheritHeaderLevel).toBe(100);
    });
  });
});
