<!--
  BaseNode stand-in with a real textarea, for tests that drive keyboard handling in a
  node surface (node-surface.svelte, for a quote-block or ordered-list). It mirrors the
  real controller's relevant contract: an `input` event on the textarea calls
  `onContentChanged` with its value. Both the textarea and a view element carry the
  real `node__content` class, so a wrapper's styles for it apply, and the view shows
  `displayContent` as the real view does for a node without markdown in it.
-->
<script lang="ts">
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';

  let {
    content = $bindable(''),
    displayContent,
    onContentChanged
  }: { content?: string; displayContent?: string } & NodeCallbackProps = $props();
</script>

<textarea
  data-testid="fake-textarea"
  class="node__content"
  value={content}
  oninput={(e) => onContentChanged?.({ content: e.currentTarget.value })}
></textarea>
<div data-testid="fake-view" class="node__content">{displayContent ?? content}</div>
