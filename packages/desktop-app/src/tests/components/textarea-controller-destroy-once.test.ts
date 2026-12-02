/**
 * The textarea controller created by createTextareaController is destroyed exactly
 * once when its component unmounts, and not at all while the component stays mounted
 * and its node type or content changes.
 */

import { describe, it, expect, afterEach, vi } from 'vitest';
import { render } from '@testing-library/svelte';
import { tick } from 'svelte';
import BaseNode from '../../lib/design/components/base-node.svelte';
import { focusManager } from '../../lib/services/focus-manager.svelte';
import { DEFAULT_PANE_ID } from '../../lib/stores/navigation.svelte';
import { TextareaController } from '../../lib/design/components/textarea-controller.svelte';

describe('textarea controller lifecycle', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    focusManager.clearEditing();
    document.body.innerHTML = '';
  });

  it('destroys the controller once on unmount and not while mounted', async () => {
    const destroy = vi.spyOn(TextareaController.prototype, 'destroy');
    const nodeId = 'destroy-once-node';
    focusManager.focusNode(nodeId, DEFAULT_PANE_ID);
    const { rerender, unmount } = render(BaseNode, { props: { nodeId, content: 'hello' } });
    await tick();
    const textarea = document.getElementById(`textarea__${DEFAULT_PANE_ID}__${nodeId}`);
    expect(textarea).not.toBeNull();

    await rerender({ nodeId, content: 'hello world' });
    await tick();
    expect(destroy).toHaveBeenCalledTimes(0);

    unmount();
    await tick();
    expect(destroy).toHaveBeenCalledTimes(1);
  });
});
