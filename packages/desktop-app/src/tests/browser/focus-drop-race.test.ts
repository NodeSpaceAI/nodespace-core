/**
 * The first character typed right after clicking into a node's view or pressing Enter
 * must not be dropped: the textarea has to be focused before the browser can dispatch
 * the next keydown. A textarea mounted for an edit session applies the session's caret
 * request and focuses itself synchronously when it is initialized; the view-mode
 * Enter/Space handler waits only for Svelte's tick(), a microtask. The first tests
 * measure, in real Chromium, that a microtask runs before a frame or a macrotask, which
 * is why neither may be used to defer focus.
 */

import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import { focusManager } from '$lib/services/focus-manager.svelte';
import { TextareaController } from '$lib/design/components/textarea-controller';

function makeController(textarea: HTMLTextAreaElement): TextareaController {
  return new TextareaController(textarea, 'test-node', 'text', 'default', {
    contentChanged: () => {},
    focus: () => {},
    blur: () => {},
    createNewNode: () => {},
    indentNode: () => {},
    outdentNode: () => {},
    navigateArrow: () => {},
    combineWithPrevious: () => {},
    deleteNode: () => {},
    directSlashCommand: () => {},
    triggerDetected: () => {},
    triggerHidden: () => {},
    nodeReferenceSelected: () => {},
    slashCommandDetected: () => {},
    slashCommandHidden: () => {},
    slashCommandSelected: () => {},
    nodeTypeConversionDetected: () => {}
  });
}

describe('Deferred-focus scheduling (Browser Mode)', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
  });

  it('a real requestAnimationFrame callback has NOT fired after one microtask turn', async () => {
    // This is the empirical basis for the whole fix: it proves that the deadline a
    // fast-following keystroke has to beat (one microtask turn -- the same wait
    // Svelte's tick() performs) is strictly shorter than requestAnimationFrame's
    // schedule in a real engine. If this ever stopped being true, rAF-deferred focus
    // would stop being racy -- but it is true, which is exactly why the original code
    // dropped keystrokes.
    let rafFired = false;
    requestAnimationFrame(() => {
      rafFired = true;
    });

    await Promise.resolve(); // one microtask turn

    expect(rafFired).toBe(false);
  });

  it('a microtask-deferred callback (what tick() resolves through) HAS run after one microtask turn', async () => {
    let ran = false;
    await Promise.resolve().then(() => {
      ran = true;
    });

    expect(ran).toBe(true);
  });

  it('a real setTimeout(fn, 0) callback has NOT fired after one microtask turn', async () => {
    // base-node.svelte's view-mode Enter/Space handler (the file:line the original issue
    // cited as the likely mechanism) deferred focus via a bare `setTimeout(fn, 0)`
    // rather than requestAnimationFrame -- a *macrotask*, not tied to the next paint at
    // all, but still strictly later than a single microtask turn. This is the empirical
    // basis for that half of the fix: it confirms the same deadline problem applies to
    // setTimeout(0), not just rAF, so deferring via tick() there is the correct fix and
    // not just an incidental match to the rAF case above.
    let fired = false;
    setTimeout(() => {
      fired = true;
    }, 0);

    await Promise.resolve(); // one microtask turn

    expect(fired).toBe(false);
  });
});

describe('a textarea mounted for an edit session is focused when it is initialized (Browser Mode)', () => {
  let textarea: HTMLTextAreaElement;

  beforeEach(() => {
    document.body.innerHTML = '';
    focusManager.clearEditing();
    textarea = document.createElement('textarea');
    document.body.appendChild(textarea);
  });

  afterEach(() => {
    focusManager.clearEditing();
  });

  it('applies a click-to-edit caret synchronously (no tick, frame or timer)', () => {
    focusManager.focusNodeAtPosition('test-node', 5, 'default');
    expect(document.activeElement).not.toBe(textarea);

    makeController(textarea).initialize('hello world');

    expect(document.activeElement).toBe(textarea);
    expect(textarea.selectionStart).toBe(5);
    expect(focusManager.session?.caret).toBeNull();
    expect(focusManager.session?.selection).toEqual({ start: 5, end: 5, direction: 'none' });
  });

  it('applies an Enter-created node caret synchronously', () => {
    focusManager.focusNodeAtPosition('test-node', 0, 'default', 'inherited');

    makeController(textarea).initialize('');

    expect(document.activeElement).toBe(textarea);
    expect(textarea.selectionStart).toBe(0);
  });

  it('a keystroke dispatched right after mount lands in the textarea', () => {
    focusManager.focusNodeAtPosition('test-node', 0, 'default');
    makeController(textarea).initialize('hello world');

    // The browser routes the next keystroke to the active element; an unfocused target
    // is how the original bug dropped a character.
    expect(document.activeElement).toBe(textarea);
    textarea.dispatchEvent(new KeyboardEvent('keydown', { key: 'U', bubbles: true }));
    textarea.value = 'U' + textarea.value;
    textarea.setSelectionRange(1, 1);
    textarea.dispatchEvent(new Event('input', { bubbles: true }));

    expect(focusManager.session?.draft).toBe('Uhello world');
  });
});
