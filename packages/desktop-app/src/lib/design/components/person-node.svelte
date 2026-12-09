<!--
  PersonNode - Wraps BaseNode for identity nodes (contacts, collaborators, stakeholders)

  Display identity is composed by the person schema's title_template
  ("{first_name} {last_name}"), so this node is read-only inline — the same
  `readonly`/`displayContentIsPlaceholder`/placeholder-template treatment
  node-row.svelte's BaseNode fallback branch gives other title_template-
  driven types (see its `nodeHasTitleTemplate`/`nodeTitleDisplay`).
  PersonNode has its own lazy-loaded node component (this file), so it
  never reaches that fallback branch and composes the same primitives
  directly: `pluginRegistry.getTitleTemplate` for the raw template string,
  `HAS_RESOLVED_CHARACTER_RE` to decide whether `node.title` has actually
  resolved to a real name yet. first_name/last_name/email are editable via
  the PersonSchemaForm property panel.
-->

<script lang="ts">
  import BaseNode from './base-node.svelte';
  import { pluginRegistry } from '$lib/plugins/plugin-registry';
  import { HAS_RESOLVED_CHARACTER_RE } from '$lib/utils/node-display-title';
  import type { NodeComponentProps } from '$lib/types/node-viewers.js';
  import { rowNodeFor } from '$lib/design/components/row-node.svelte';

  let {
    nodeId,
    autoFocus = false,
    ...callbacks
  }: NodeComponentProps = $props();

  const row = rowNodeFor(() => nodeId);
  const content = $derived(row.content);
  const nodeType = $derived(row.nodeType);
  const children = $derived(row.children);

  const editableConfig = { allowMultiline: false };

  const title = $derived(row.node.title);
  const titleResolved = $derived(!!title && HAS_RESOLVED_CHARACTER_RE.test(title));
  const displayContent = $derived(
    titleResolved ? (title as string) : (pluginRegistry.getTitleTemplate(nodeType) ?? '')
  );
</script>

<BaseNode
  {nodeId}
  {nodeType}
  {autoFocus}
  {content}
  {children}
  {editableConfig}
  readonly
  displayContentIsPlaceholder={!titleResolved}
  {displayContent}
  {...callbacks}
/>
