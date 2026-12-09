<!--
  CheckboxNode - Wraps BaseNode with checkbox-specific functionality

  Responsibilities:
  - Derives checked state from content prefix ("- [x] " = checked, "- [ ] " = unchecked)
  - Hides the "- [ ] " / "- [x] " prefix in display mode via displayContent
  - Handles icon click to toggle checked state by rewriting the content prefix
  - No separate state property — checked/unchecked is encoded entirely in content
  - Forwards all other events to BaseNode

  Content format: "- [ ] Buy milk" (unchecked) / "- [x] Buy milk" (checked)
  The full markdown line is stored as-is; checked state is derived from the prefix.
-->

<script lang="ts">
  import BaseNode from '$lib/design/components/base-node.svelte';
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';
  import { rowNodeFor } from '$lib/design/components/row-node.svelte';

  let {
    nodeId,
    autoFocus = false,
    ...callbacks
  }: {
    nodeId: string;
    autoFocus?: boolean;
  } & NodeCallbackProps = $props();

  const row = rowNodeFor(() => nodeId);
  const content = $derived(row.content);
  const nodeType = $derived(row.nodeType);
  const children = $derived(row.children);
  const metadata = $derived(row.metadata);

  // Derive checked state purely from content — no separate property needed
  let isChecked = $derived(content.startsWith('- [x] ') || content.startsWith('- [X] '));

  // Pass checked state via metadata so the icon registry can render the correct icon state.
  // This is ephemeral/derived — it is never written as a node property.
  let checkboxMetadata = $derived({
    ...metadata,
    taskState: isChecked ? 'completed' : 'pending'
  });

  // Display mode: strip the "- [ ] " / "- [x] " prefix so only the text is shown
  let displayContent = $derived(content.replace(/^- \[[ xX]\] /, ''));

  /**
   * Icon click toggles the checked state by rewriting the content prefix.
   * No property writes — state lives entirely in content.
   */
  function handleIconClick() {
    let newContent: string;
    if (isChecked) {
      newContent = '- [ ] ' + content.replace(/^- \[[xX]\] /, '');
    } else {
      newContent = '- [x] ' + content.replace(/^- \[ \] /, '');
    }
    callbacks.onContentChanged?.({ content: newContent });
  }
</script>

<div
  class="checkbox-node-wrapper"
  class:checked={isChecked}
  role="group"
  aria-label="Checkbox node"
>
  <BaseNode
    {nodeId}
    {nodeType}
    {autoFocus}
    {content}
    {displayContent}
    {children}
    metadata={checkboxMetadata}
    {...callbacks}
    onIconClick={handleIconClick}
  />
</div>

<style>
  .checkbox-node-wrapper {
    position: relative;
  }

  /* Strike-through text when checked, matching task-completed pattern */
  .checkbox-node-wrapper.checked :global(.node__content) {
    text-decoration: line-through;
    opacity: 0.6;
  }
</style>
