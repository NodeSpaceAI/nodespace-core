<!--
  CodeBlockView - the view-mode content of a code-block row: Mermaid diagram, syntax
  highlighted lines, or plain text while the highlighter loads. BaseNode renders it in
  place of its markdown view.
-->
<script lang="ts">
  import ViewModeRenderer from './view-mode-renderer.svelte';
  import type { CodeBlockState } from './code-block-state.svelte';

  let { code }: { code: CodeBlockState } = $props();

  // Inject sanitized SVG into the container via DOM, avoiding {@html}. sanitizeSvg()
  // strips all scripts and event handlers before the renderer stores it.
  $effect(() => {
    if (code.mermaidContainer) {
      code.mermaidContainer.innerHTML = code.renderer.mermaidSvg ?? '';
    }
  });
</script>

{#if code.language === 'mermaid'}
  {#if code.renderer.mermaidSvg}
    <div class="mermaid-output" bind:this={code.mermaidContainer}></div>
  {:else if code.renderer.mermaidError}
    <div class="mermaid-error">{code.renderer.mermaidError}</div>
  {:else}
    <div class="code-loading">Rendering diagram...</div>
  {/if}
{:else if code.renderer.highlightedLines}
  <div class="highlighted-code">
    {#each code.renderer.highlightedLines as line}
      <div class="code-line">
        {#each line as token}
          <span
            style="color: {token.color}{token.fontStyle ? `; font-style: ${token.fontStyle}` : ''}{token.fontWeight ? `; font-weight: ${token.fontWeight}` : ''}"
            >{token.content}</span
          >
        {/each}
        {#if line.length === 0}<br />{/if}
      </div>
    {/each}
  </div>
{:else}
  <!-- Plain text: the highlighter has not loaded or the language is not supported -->
  <ViewModeRenderer content={code.displayContent} disableMarkdown={true} />
{/if}
