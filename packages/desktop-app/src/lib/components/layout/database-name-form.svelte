<!--
  DatabaseNameForm - the name field and its buttons, owned by DatabaseNameDialog.
  Mounted with the dialog's content, so the field starts from `initialValue` on
  every open and is never reseeded while the dialog stays open.
-->
<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import { Button } from '$lib/components/ui/button';
  import * as Dialog from '$lib/components/ui/dialog';
  import { Input } from '$lib/components/ui/input';

  interface Props {
    label: string;
    confirmLabel: string;
    placeholder?: string;
    initialValue?: string;
    onConfirm: (_name: string) => void;
    onCancel: () => void;
  }

  let { label, confirmLabel, placeholder = '', initialValue = '', onConfirm, onCancel }: Props =
    $props();

  let name = $state(untrack(() => initialValue));
  let inputRef = $state<HTMLInputElement | null>(null);

  // Select the text once the dialog's content is on screen.
  onMount(() => {
    const timer = setTimeout(() => inputRef?.select(), 0);
    return () => clearTimeout(timer);
  });

  const trimmed = $derived(name.trim());
  const canConfirm = $derived(trimmed.length > 0);

  function confirm() {
    if (!canConfirm) return;
    onConfirm(trimmed);
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === 'Enter') {
      event.preventDefault();
      confirm();
    }
  }
</script>

<div class="grid gap-2">
  <label class="text-muted-foreground text-sm font-medium" for="database-name-input">
    {label}
  </label>
  <Input
    id="database-name-input"
    bind:ref={inputRef}
    bind:value={name}
    {placeholder}
    onkeydown={handleKeydown}
  />
</div>

<Dialog.Footer>
  <Button variant="ghost" onclick={onCancel}>Cancel</Button>
  <Button variant="default" disabled={!canConfirm} onclick={confirm}>{confirmLabel}</Button>
</Dialog.Footer>
