<!--
  BaseNode stand-in with a real textarea, for tests that drive keyboard handling in a
  `*Node` wrapper (quote-block-node.svelte). It mirrors the real controller's relevant
  contract: an `input` event on the textarea calls `onContentChanged` with its value.
-->
<script lang="ts">
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';

  let {
    content = $bindable(''),
    onContentChanged
  }: { content?: string } & NodeCallbackProps = $props();
</script>

<textarea
  data-testid="fake-textarea"
  value={content}
  oninput={(e) => onContentChanged?.({ content: e.currentTarget.value })}
></textarea>
