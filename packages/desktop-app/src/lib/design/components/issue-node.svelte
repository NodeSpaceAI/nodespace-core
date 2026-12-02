<!--
  IssueNode - An issue in the outline

  An issue is a task that is development work, and in the outline it behaves as a task
  does: the same state icon, the same click-to-advance, the same open button. This
  component renders TaskNode for the `issue` type and passes its callbacks on, so every rule
  of a task row holds for an issue row. What sets an issue apart (its review statuses,
  its pull request and commits) is in its properties form, IssueSchemaForm.
-->

<script lang="ts">
  import TaskNode from './task-node.svelte';
  import type { NodeCallbackProps } from '$lib/design/components/node-row-types';

  // TaskNode reads the node (an issue) from the store by id
  let {
    nodeId,
    autoFocus = false,
    ...callbacks
  }: {
    nodeId: string;
    autoFocus?: boolean;
  } & NodeCallbackProps = $props();
</script>

<TaskNode {nodeId} {autoFocus} {...callbacks} />
