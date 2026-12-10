<!--
  GenericSchemaForm - Schema-driven property form for custom node types

  Renders fields from a SchemaNode definition as appropriate inputs.
  Used by BaseNodeViewer for any node type with no registered plugin schema form —
  user-defined schema types and core types without a hardcoded form (e.g. project).

  Field type → control:
  - leaf fields (string/text, number, boolean, enum, date, datetime) → SchemaFieldLeaf
  - object/array → summary trigger opening the shared NestedPropertyModal

  `protection: 'system'` fields (e.g. a PTY chat's `transcript`, never
  actually reached today since the chat types have their own dedicated viewers) are
  filtered out of every list below: system-managed fields must never render
  as a user-editable control.

  A core type's schema fields (e.g. project's status/start_date) are read from and
  written to the node's top-level typed fields; every other field lives flat in
  node.properties[field.name] — see schema-field-resolution.ts.

  A field declaring `unique` gets the suggest-don't-block duplicate suggestion
  on blur (ADR-065, UniqueFieldCheck) — for any type, driven by the schema flag.

  A skill shows the skills closest to it after a save that compared them
  (SkillComparisonPanel).

  Shell chrome (Collapsible, trigger row, Relationships gate, NestedPropertyModal) is owned
  by TypedFormShell — this component supplies only the field grid.

  Props:
  - nodeId: ID of the node to display properties for
  - schema: SchemaNode definition to render fields from
-->

<script lang="ts" module>
  // Numbers each form, for the keys it reports focus under.
  let formInstances = 0;
</script>

<script lang="ts">
  import { declaredFields } from '$lib/types/schema-node';
  import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
  import { resolveFieldValue, buildFieldWrite } from '$lib/components/schema/schema-field-resolution';
  import { evaluateTitleTemplate } from '$lib/utils/title-template';
  import { pushComputedTitle } from '$lib/utils/title-preview';
  import type { SchemaNode, SchemaField } from '$lib/types/schema-node';
  import type { Node } from '$lib/types';
  import { labelForField } from '$lib/utils/schema-field-label';
  import { isUserVisibleField } from '$lib/utils/schema-field-visibility';
  import TypedFormShell from './typed-form-shell.svelte';
  import SchemaFieldLeaf from './schema-field-leaf.svelte';
  import NestedFieldTrigger from './nested-field-trigger.svelte';
  import UniqueFieldSuggestion from './unique-field-suggestion.svelte';
  import SkillComparisonPanel from './skill-comparison-panel.svelte';
  import { isA } from '$lib/types/core-node-types';
  import { skillComparisons } from '$lib/stores/skill-comparisons.svelte';
  import { onDestroy } from 'svelte';
  import { UniqueFieldCheck, isUniqueField } from './unique-field-check.svelte';
  import { isNestedField } from '$lib/utils/nested-property-ops';
  import {
    requiredFieldsWithoutDefault,
    missingRequiredFields
  } from '$lib/services/schema-authoring';

  let { nodeId, schema, autoOpen = false }: { nodeId: string; schema: SchemaNode; autoOpen?: boolean } = $props();

  // System-managed fields (e.g. a PTY chat's `transcript`) are never
  // user-editable — filtered out of every list below (rendering, field-count
  // stats) rather than just the one that happened to be reachable when this
  // was written. Not currently reachable in production (the only core types
  // with system fields, ai-chat and collection, both have dedicated viewers
  // that bypass this component entirely), but a real gap if anything ever
  // renders a system-field type through this generic per-field loop.
  const visibleFields = $derived(declaredFields(schema).filter(isUserVisibleField));

  const node = $derived<Node | null>(nodeId ? (sharedNodeStore.getNode(nodeId) ?? null) : null);

  // A skill's use_for and not_for report focus to skillComparisons, so its
  // close skills stay hidden while either is being typed in. The key names
  // this form, since another pane may show the same skill.
  const SKILL_TEXT_FIELDS = ['use_for', 'not_for'];
  const editKey = `generic-schema-form-${++formInstances}`;

  // The node each field's edit began on, so the edit ends on that node even
  // if the form has moved to another since.
  const editingNodeIds = new Map<string, string>();

  function beginSkillEdit(field: SchemaField) {
    if (!node || !isA(node.nodeType, 'skill') || !SKILL_TEXT_FIELDS.includes(field.name)) return;
    const key = `${editKey}-${field.name}`;
    editingNodeIds.set(key, nodeId);
    skillComparisons.beginEditing(nodeId, key);
  }

  function endSkillEdit(field: SchemaField) {
    const key = `${editKey}-${field.name}`;
    const id = editingNodeIds.get(key);
    if (id === undefined) return;
    editingNodeIds.delete(key);
    skillComparisons.endEditing(id, key);
  }

  // A form that goes away with a field focused never reports its blur.
  onDestroy(() => {
    for (const [key, id] of editingNodeIds) skillComparisons.endEditing(id, key);
    editingNodeIds.clear();
  });

  // One duplicate check per `unique` field, rebuilt whenever the schema or
  // the node changes — the instance can be reused across nodes, and a
  // suggestion computed for the previous one must not linger.
  const uniqueChecks = $derived.by(() => {
    void nodeId;
    return new Map(
      visibleFields
        .filter(isUniqueField)
        .map((field) => [field.name, new UniqueFieldCheck(schema.id, field.name)])
    );
  });

  const fieldStats = $derived.by(() => {
    let filled = 0;
    for (const field of visibleFields) {
      const value = getFieldValue(field.name);
      if (value !== null && value !== undefined && value !== '') filled++;
    }
    return { filled, total: visibleFields.length };
  });

  // A new instance that is not saved yet lives only in the store; it is saved
  // once every required field without a default has a value. These are the
  // ones still missing (empty once saved).
  const pendingFieldNames = $derived.by((): string[] => {
    if (!node || !sharedNodeStore.isUnsavedPlaceholder(nodeId)) return [];
    return missingRequiredFields(node, requiredFieldsWithoutDefault(schema));
  });
  const pendingFieldLabels = $derived(
    visibleFields.filter((f) => pendingFieldNames.includes(f.name)).map(labelForField)
  );

  function getFieldValue(fieldName: string): unknown {
    if (!node) return undefined;
    return resolveFieldValue(node, fieldName);
  }

  function updateField(fieldName: string, value: unknown) {
    if (!node) return;
    // Written to wherever getFieldValue reads it: a typed core field as a typed
    // change (routed by the store to the type's typed update), anything else
    // into properties.
    sharedNodeStore.updateNode(nodeId, buildFieldWrite(node, fieldName, value), {
      type: 'viewer',
      viewerId: 'generic-schema-form'
    });
    updateTitlePreview(fieldName, value);
  }

  /**
   * Per ADR-077: for a title_template-bearing schema, the editing client
   * computes its own title instantly from in-progress field values — no
   * dependency on the backend round trip or a `NodeUpdated` echo. Pushed via
   * `pushComputedTitle` (isComputedField — skips persistence/OCC entirely, a
   * pure, synchronous local UI echo), so every reader of the store (header,
   * tab, inline row) reflects it immediately, not just this form's own
   * fields. No-op for a schema with no `titleTemplate` (the overwhelming
   * majority of schemas today).
   *
   * Passes `schema.fields` through to `evaluateTitleTemplate` so an enum
   * field referenced by the template resolves to its label — matching
   * `compute_title()`'s actual backend behavior (`interpolate_title_template
   * _with_schema`), which does the same enum resolution. Skipping this would
   * show the raw stored value (e.g. "p1") in the instant preview while the
   * backend's own persisted title shows the label ("P1 - Critical") once its
   * round trip lands — a visible flash from one to the other.
   *
   * `fieldName`/`value` are this call's OWN edit, read fresh off the event
   * rather than through `getFieldValue` (which would still see the
   * pre-write store value) — every OTHER field's value comes from the
   * current store snapshot via `getFieldValue`.
   */
  function updateTitlePreview(fieldName: string, value: unknown) {
    if (!node || !schema.titleTemplate) return;
    const fieldValues: Record<string, unknown> = { [fieldName]: value };
    for (const field of declaredFields(schema)) {
      if (field.name === fieldName) continue;
      fieldValues[field.name] = getFieldValue(field.name);
    }
    const title = evaluateTitleTemplate(schema.titleTemplate, fieldValues, declaredFields(schema));
    pushComputedTitle(nodeId, node, title, 'generic-schema-form');
  }
</script>

{#if node}
  <TypedFormShell
    {nodeId}
    {fieldStats}
    hasFields={visibleFields.length > 0}
    {autoOpen}
    {getFieldValue}
    onFieldChange={updateField}
  >
    {#snippet fields(openNestedModal: (_field: SchemaField) => void)}
      {#if pendingFieldLabels.length > 0}
        <p class="mb-3 text-sm text-muted-foreground" role="status" data-testid="pending-fields-note">
          Not saved yet. Fill in {pendingFieldLabels.join(', ')} to save this {schema.content.toLowerCase()}.
        </p>
      {/if}
      <div class="grid grid-cols-2 gap-4">
        {#each visibleFields as field (field.name)}
          {@const fieldId = `generic-${nodeId}-${field.name}`}
          {@const uniqueCheck = uniqueChecks.get(field.name)}
          <div
            class="space-y-2"
            onfocusin={() => beginSkillEdit(field)}
            onfocusout={() => endSkillEdit(field)}
          >
            <label for={fieldId} class="text-sm font-medium">
              {labelForField(field)}
              {#if pendingFieldNames.includes(field.name)}
                <span class="ml-1 text-xs font-normal text-destructive" data-testid="field-needed"
                  >Needed to save</span
                >
              {/if}
            </label>

            {#if isNestedField(field)}
              <NestedFieldTrigger
                {field}
                {fieldId}
                value={getFieldValue(field.name)}
                onopen={() => openNestedModal(field)}
              />
            {:else}
              <SchemaFieldLeaf
                {field}
                {fieldId}
                value={getFieldValue(field.name)}
                onChange={(newValue) => updateField(field.name, newValue)}
                onCommit={uniqueCheck ? (value) => void uniqueCheck.check(nodeId, value) : undefined}
              />
            {/if}
          </div>
          {#if uniqueCheck}
            <div class="col-span-2 empty:hidden">
              <UniqueFieldSuggestion check={uniqueCheck} {field} />
            </div>
          {/if}
        {/each}
      </div>
    {/snippet}
  </TypedFormShell>
  <!-- Outside the collapsible shell, so a rename made in the header shows its
       close skills while the fields are collapsed. -->
  {#if isA(node.nodeType, 'skill')}
    <SkillComparisonPanel {nodeId} />
  {/if}
{/if}
