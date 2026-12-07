<!--
  CollectionMoveDialog — pick the collection to put another collection into.

  The choices are the collections the moved one can actually go into (the
  caller leaves out itself, its parents and everything inside it), so the dialog
  never offers a move that would make a cycle. It is the keyboard route to what
  dragging a row onto another does.
-->
<script lang="ts">
  import * as Dialog from '$lib/components/ui/dialog';
  import CollectionMoveForm from './collection-move-form.svelte';

  interface Props {
    open: boolean;
    /** The collection being moved. */
    name: string;
    /** The collections it can go into. */
    targets: { id: string; name: string }[];
    onMove: (_parentId: string) => void;
  }

  let { open = $bindable(false), name, targets, onMove }: Props = $props();
</script>

<Dialog.Root bind:open>
  <Dialog.Content class="sm:max-w-md">
    <Dialog.Header>
      <Dialog.Title>Move “{name}”</Dialog.Title>
      <Dialog.Description>
        Put it inside another collection. It stays in the collections it is already in.
      </Dialog.Description>
    </Dialog.Header>

    <!-- Mounted only while open: the form starts on the first choice each time
         the dialog opens, even when it is reopened while its closing content is
         still mounted for an exit animation, and a recomputed list of choices
         while it is open does not undo what the person has picked. -->
    {#if open}
      <CollectionMoveForm
        {targets}
        onMove={(parentId) => {
          onMove(parentId);
          open = false;
        }}
        onCancel={() => (open = false)}
      />
    {/if}
  </Dialog.Content>
</Dialog.Root>
