/**
 * The edit session the focus manager owns: who opens and retargets it, which textarea
 * may write it or close it, and when a remote change reaches its draft.
 */
import { describe, it, expect, beforeEach } from 'vitest';
import { focusManager, type EditSurface } from '$lib/services/focus-manager.svelte';

function surface(): EditSurface & { placements: number; shown: number } {
  return {
    placements: 0,
    shown: 0,
    applySessionPlacement() {
      this.placements++;
    },
    showDraft() {
      this.shown++;
    }
  };
}

const sel = (start: number, end = start) => ({ start, end, direction: 'none' as const });

describe('focusManager edit session', () => {
  beforeEach(() => {
    focusManager.clearEditing();
  });

  describe('opening and retargeting', () => {
    it('opens a session naming the node and the pane, with the caret request', () => {
      focusManager.focusNodeAtPosition('a', 4, 'pane-1');

      expect(focusManager.editingNodeId).toBe('a');
      expect(focusManager.editingPaneId).toBe('pane-1');
      expect(focusManager.cursorPosition).toEqual({ type: 'absolute', position: 4 });
      expect(focusManager.sessionFor('a', 'pane-1')).not.toBeNull();
      expect(focusManager.sessionFor('a', 'pane-2')).toBeNull();
    });

    it('opens a new session when the same node is focused in another pane', () => {
      focusManager.focusNode('a', 'pane-1');
      const first = focusManager.session;
      focusManager.focusNode('a', 'pane-2');

      expect(focusManager.session).not.toBe(first);
      expect(focusManager.editingPaneId).toBe('pane-2');
    });

    it('records each caret request kind', () => {
      focusManager.focusNodeAtLine('a', 'p', 2, false);
      expect(focusManager.cursorPosition).toEqual({ type: 'line-column', line: 2, skipSyntax: false });
      focusManager.focusNodeFromArrowNav('b', 'down', 120, 'p');
      expect(focusManager.cursorPosition).toEqual({
        type: 'arrow-navigation',
        direction: 'down',
        pixelOffset: 120
      });
      focusManager.focusNodeFromInheritedType('c', 3, 'p');
      expect(focusManager.cursorPosition).toEqual({ type: 'inherited-type', position: 3 });
    });

    it('retargets an open session and applies the request to its attached textarea at once', () => {
      focusManager.focusNode('a', 'p');
      const s = surface();
      focusManager.attachSurface('a', 'p', s, 'hello');
      const session = focusManager.session;

      focusManager.focusNodeAtPosition('a', 2, 'p');

      expect(focusManager.session).toBe(session);
      expect(focusManager.session?.draft).toBe('hello');
      expect(s.placements).toBe(1);
    });

    it('ensureSession keeps an open session on the same node and pane', () => {
      focusManager.focusNodeAtPosition('a', 3, 'p');
      const session = focusManager.session;
      focusManager.ensureSession('a', 'p');

      expect(focusManager.session).toBe(session);
      expect(focusManager.cursorPosition).toEqual({ type: 'absolute', position: 3 });

      focusManager.ensureSession('b', 'p');
      expect(focusManager.editingNodeId).toBe('b');
      expect(focusManager.cursorPosition).toEqual({ type: 'default', skipSyntax: true });
    });
  });

  describe('a type conversion', () => {
    it('that replaces the row component detaches the textarea and drops the draft', () => {
      focusManager.focusNode('a', 'p');
      const old = surface();
      focusManager.attachSurface('a', 'p', old, '# hi');
      focusManager.recordEdit(old, '# hi', sel(4));

      focusManager.focusNodeFromTypeConversion('a', 4, 'p', true);

      const session = focusManager.session;
      expect(session?.surface).toBeNull();
      expect(session?.draft).toBeNull();
      expect(session?.caret).toEqual({ type: 'node-type-conversion', position: 4 });
      expect(old.placements).toBe(0);

      // The detached textarea's blur, fired as it is removed, does not end the session.
      focusManager.closeFromSurface(old);
      expect(focusManager.session).toBe(session);

      // The replacement takes the converted content from the store.
      const replacement = surface();
      focusManager.attachSurface('a', 'p', replacement, 'hi');
      expect(session?.draft).toBe('hi');
      expect(session?.base).toBe('hi');
    });

    it('that keeps the row component retargets the mounted textarea', () => {
      focusManager.focusNode('a', 'p');
      const s = surface();
      focusManager.attachSurface('a', 'p', s, 'text');

      focusManager.focusNodeFromTypeConversion('a', 2, 'p', false);

      expect(focusManager.session?.surface).toBe(s);
      expect(focusManager.session?.draft).toBe('text');
      expect(s.placements).toBe(1);
    });
  });

  describe('the attached textarea', () => {
    it('takes the store content as base and draft only when the session has no draft', () => {
      focusManager.focusNode('a', 'p');
      const first = surface();
      focusManager.attachSurface('a', 'p', first, 'stored');
      focusManager.recordEdit(first, 'stored and typed', sel(16));

      const second = surface();
      const session = focusManager.attachSurface('a', 'p', second, 'stored');

      expect(session?.draft).toBe('stored and typed');
      expect(session?.base).toBe('stored');
      expect(session?.surface).toBe(second);
    });

    it('is not attached when its node is not in session in its pane', () => {
      focusManager.focusNode('a', 'p');
      expect(focusManager.attachSurface('a', 'other', surface(), 'x')).toBeNull();
      expect(focusManager.attachSurface('b', 'p', surface(), 'x')).toBeNull();
    });

    it('is the only one that records edits and selections', () => {
      focusManager.focusNode('a', 'p');
      const attached = surface();
      const stale = surface();
      focusManager.attachSurface('a', 'p', attached, 'one');

      focusManager.recordEdit(stale, 'stale', sel(5));
      focusManager.recordSelection(stale, sel(1));
      expect(focusManager.session?.draft).toBe('one');
      expect(focusManager.session?.selection).toBeNull();

      focusManager.recordEdit(attached, 'one two', sel(7));
      focusManager.recordSelection(attached, sel(2, 5));
      expect(focusManager.session?.draft).toBe('one two');
      expect(focusManager.session?.selection).toEqual(sel(2, 5));
    });

    it('is the only one whose blur closes the session', () => {
      focusManager.focusNode('a', 'p');
      const attached = surface();
      focusManager.attachSurface('a', 'p', attached, 'x');

      focusManager.closeFromSurface(surface());
      expect(focusManager.session).not.toBeNull();

      focusManager.closeFromSurface(attached);
      expect(focusManager.session).toBeNull();
    });
  });

  describe('a remote change', () => {
    it('reaches a session whose draft equals its base, with the selection clamped', () => {
      focusManager.focusNode('a', 'p');
      const s = surface();
      focusManager.attachSurface('a', 'p', s, 'a long line');
      focusManager.recordSelection(s, sel(9, 11));

      expect(focusManager.hasUnsavedDraft('a')).toBe(false);
      focusManager.acceptRemoteContent('a', 'short');

      const session = focusManager.session;
      expect(session?.draft).toBe('short');
      expect(session?.base).toBe('short');
      expect(session?.selection).toEqual(sel(5, 5));
      expect(s.shown).toBe(1);
    });

    it('does not reach a session with an unsaved draft', () => {
      focusManager.focusNode('a', 'p');
      const s = surface();
      focusManager.attachSurface('a', 'p', s, 'base');
      focusManager.recordEdit(s, 'base typed', sel(10));

      expect(focusManager.hasUnsavedDraft('a')).toBe(true);
      focusManager.acceptRemoteContent('a', 'theirs');

      expect(focusManager.session?.draft).toBe('base typed');
      expect(focusManager.session?.base).toBe('base');
      expect(s.shown).toBe(0);
    });

    it('does not reach a session on another node or one with no textarea yet', () => {
      focusManager.focusNode('a', 'p');
      focusManager.acceptRemoteContent('a', 'theirs');
      expect(focusManager.session?.draft).toBeNull();

      const s = surface();
      focusManager.attachSurface('a', 'p', s, 'mine');
      focusManager.acceptRemoteContent('b', 'theirs');
      expect(focusManager.session?.draft).toBe('mine');
      expect(focusManager.hasUnsavedDraft('b')).toBe(false);
    });
  });
});
