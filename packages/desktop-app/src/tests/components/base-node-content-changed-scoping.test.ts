/**
 * A textarea writes only the edit session it is attached to.
 *
 * TextareaController.insertNodeReference() is not driven by a DOM event on its own
 * textarea: base-node.svelte's handleAutocompleteSelect awaits a backend round trip
 * before calling it, and by then the session can have moved to another node. The
 * stale textarea's edit must not reach that node's session (its draft or its pending
 * caret request). The test renders BaseNode and calls insertNodeReference() on the
 * controller the mounted textarea carries, the same path production takes.
 */

import { describe, it, expect, afterEach } from 'vitest';
import { render } from '@testing-library/svelte';
import { tick } from 'svelte';
import BaseNode from '../../lib/design/components/base-node.svelte';
import { focusManager } from '../../lib/services/focus-manager.svelte';
import { DEFAULT_PANE_ID } from '../../lib/stores/navigation.svelte';
import type { TextareaController } from '../../lib/design/components/textarea-controller';

interface ControllerHost {
  _textareaController?: TextareaController;
}

async function renderEditingNode(nodeId: string): Promise<HTMLTextAreaElement> {
  focusManager.focusNode(nodeId, DEFAULT_PANE_ID);
  render(BaseNode, { props: { nodeId, content: 'hello' } });
  await tick();
  const textarea = document.getElementById(
    `textarea__${DEFAULT_PANE_ID}__${nodeId}`
  ) as HTMLTextAreaElement | null;
  if (!textarea) {
    throw new Error(`Expected an editing textarea for node ${nodeId}`);
  }
  return textarea;
}

function getController(textarea: HTMLTextAreaElement): TextareaController {
  const controller = (textarea as unknown as ControllerHost)._textareaController;
  if (!controller) {
    throw new Error('TextareaController was not attached to the textarea element');
  }
  return controller;
}

describe('a textarea writes only its own edit session', () => {
  afterEach(() => {
    focusManager.clearEditing();
    document.body.innerHTML = '';
  });

  it("does not write another node's session from a stale textarea", async () => {
    const textareaA = await renderEditingNode('node-a');
    const controllerA = getController(textareaA);

    // Give node A a mention session, as typing "@world" would.
    textareaA.value = 'Hello @world';
    textareaA.selectionStart = 12;
    textareaA.selectionEnd = 12;
    textareaA.dispatchEvent(new Event('input', { bubbles: true }));

    // While A's mention request is in flight, the session moves to node B.
    focusManager.focusNodeFromTypeConversion('node-b', 3, DEFAULT_PANE_ID, false);

    controllerA.insertNodeReference('new-node-id', 'New Node');

    const session = focusManager.session;
    expect(session?.nodeId).toBe('node-b');
    expect(session?.caret).toEqual({ type: 'node-type-conversion', position: 3 });
    expect(session?.draft).toBeNull();
  });

  it('records its own edit in its session', async () => {
    const textareaA = await renderEditingNode('node-a');
    const controllerA = getController(textareaA);

    textareaA.value = 'Hello @world';
    textareaA.selectionStart = 12;
    textareaA.selectionEnd = 12;
    textareaA.dispatchEvent(new Event('input', { bubbles: true }));

    controllerA.insertNodeReference('new-node-id', 'New Node');

    const expected = 'Hello [New Node](nodespace://new-node-id)';
    expect(textareaA.value).toBe(expected);
    expect(focusManager.session?.draft).toBe(expected);
    expect(focusManager.session?.selection?.start).toBe(expected.length);
  });
});
