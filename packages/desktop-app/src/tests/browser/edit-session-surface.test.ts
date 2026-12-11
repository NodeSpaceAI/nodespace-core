/**
 * The textarea that shows an edit session, in a real browser (Chromium and WebKit). In
 * Chromium a textarea removed while focused blurs synchronously, still connected; WebKit
 * fires no blur. Either way, removal must not end the session the row's next textarea
 * takes over, and must end it when none does. Leaving the textarea ends it too.
 */
import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import { TextareaController } from '$lib/design/components/textarea-controller';
import { focusManager } from '$lib/services/focus-manager.svelte';

const noop = () => {};
const events = {
  contentChanged: noop,
  focus: noop,
  blur: noop,
  createNewNode: noop,
  indentNode: noop,
  outdentNode: noop,
  navigateArrow: noop,
  combineWithPrevious: noop,
  deleteNode: noop,
  directSlashCommand: noop,
  triggerDetected: noop,
  triggerHidden: noop,
  nodeReferenceSelected: noop,
  slashCommandDetected: noop,
  slashCommandHidden: noop,
  slashCommandSelected: noop,
  nodeTypeConversionDetected: noop
};

function mount(content: string): { textarea: HTMLTextAreaElement; controller: TextareaController } {
  const textarea = document.createElement('textarea');
  document.body.appendChild(textarea);
  const controller = new TextareaController(textarea, 'node', 'text', 'pane', events);
  controller.initialize(content);
  return { textarea, controller };
}

const settle = () => new Promise<void>((resolve) => globalThis.queueMicrotask(resolve));

describe('the textarea of an edit session (Browser Mode)', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
    focusManager.clearEditing();
  });

  afterEach(() => {
    focusManager.clearEditing();
  });

  it('a textarea removed while focused does not end the session; the next one takes it over', async () => {
    focusManager.focusNodeAtPosition('node', 5, 'pane');
    const first = mount('hello');
    first.textarea.value = 'hello world';
    first.textarea.setSelectionRange(8, 8);
    first.textarea.dispatchEvent(new Event('input', { bubbles: true }));
    expect(document.activeElement).toBe(first.textarea);

    // The row re-renders: its textarea goes (blurring as it goes) and a new one mounts.
    first.textarea.remove();
    first.controller.destroy();
    const second = mount('hello');
    await settle();

    expect(focusManager.sessionFor('node', 'pane')?.surface).toBe(second.controller);
    expect(second.textarea.value).toBe('hello world');
    expect(second.textarea.selectionStart).toBe(8);
    expect(document.activeElement).toBe(second.textarea);
  });

  it('a textarea removed while focused with no textarea taking over ends the session', async () => {
    focusManager.focusNode('node', 'pane');
    const { textarea, controller } = mount('hello');
    textarea.value = 'hello typed';
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
    expect(document.activeElement).toBe(textarea);

    // The node is deleted or its pane closes: the row goes and nothing replaces it.
    textarea.remove();
    controller.destroy();
    await settle();

    expect(focusManager.session).toBeNull();
    expect(focusManager.hasUnsavedDraft('node')).toBe(false);
  });

  it('leaving the textarea ends the session', async () => {
    focusManager.focusNode('node', 'pane');
    const { textarea } = mount('hello');
    const elsewhere = document.createElement('input');
    document.body.appendChild(elsewhere);

    elsewhere.focus();
    expect(document.activeElement).not.toBe(textarea);
    await settle();

    expect(focusManager.session).toBeNull();
  });
});
