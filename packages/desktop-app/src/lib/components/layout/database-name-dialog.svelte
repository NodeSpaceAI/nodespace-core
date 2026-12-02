<script lang="ts">
  import * as Dialog from '$lib/components/ui/dialog';
  import DatabaseNameForm from './database-name-form.svelte';

  interface Props {
    open: boolean;
    title: string;
    description?: string;
    label: string;
    confirmLabel: string;
    placeholder?: string;
    initialValue?: string;
    onConfirm: (_name: string) => void;
  }

  let {
    open = $bindable(false),
    title,
    description,
    label,
    confirmLabel,
    placeholder = '',
    initialValue = '',
    onConfirm
  }: Props = $props();
</script>

<Dialog.Root bind:open>
  <Dialog.Content class="sm:max-w-md">
    <Dialog.Header>
      <Dialog.Title>{title}</Dialog.Title>
      {#if description}
        <Dialog.Description>{description}</Dialog.Description>
      {/if}
    </Dialog.Header>

    <!-- The form is mounted with the dialog's content, so its field is seeded
         from initialValue each time the dialog opens and a later change of
         initialValue does not overwrite typed text. -->
    <DatabaseNameForm
      {label}
      {confirmLabel}
      {placeholder}
      {initialValue}
      onConfirm={(name) => {
        onConfirm(name);
        open = false;
      }}
      onCancel={() => (open = false)}
    />
  </Dialog.Content>
</Dialog.Root>
