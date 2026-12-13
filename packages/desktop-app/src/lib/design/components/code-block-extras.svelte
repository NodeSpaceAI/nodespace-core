<!--
  CodeBlockExtras - what a code-block row shows beside its editor: the Mermaid split
  preview while editing, the language selector and the copy button. It also drives the
  renderer that CodeBlockView shows, so it is mounted for as long as the row is a code
  block.
-->
<script lang="ts">
  import { onDestroy } from 'svelte';
  import { currentTheme } from '$lib/design/theme';
  import type { ContentChangedDetail } from './node-row-types';
  import {
    CODE_LANGUAGES,
    extractCodeContent,
    type CodeBlockState
  } from './code-block-state.svelte';

  let {
    code,
    nodeId,
    wrapper,
    onContentChanged
  }: {
    code: CodeBlockState;
    nodeId: string;
    /** The row's wrapper element, for closing the dropdown on an outside click. */
    wrapper: () => HTMLElement | undefined;
    onContentChanged?: (_detail: ContentChangedDetail) => void;
  } = $props();

  // Highlighting follows the app's theme store, not the OS colour scheme.
  const isDark = $derived($currentTheme === 'dark');

  $effect(() => {
    if (code.previewContainer) {
      code.previewContainer.innerHTML = code.renderer.previewSvg ?? '';
    }
  });

  // The view re-renders when the language, the text or the theme changes, but not while
  // editing.
  $effect(() => {
    if (code.isEditing) return;
    code.renderer.render(code.displayContent.trim(), code.language, nodeId, isDark);
  });

  // The Mermaid split preview follows the edit text, debounced by the renderer.
  $effect(() => {
    if (!code.isEditing || code.language !== 'mermaid') {
      code.renderer.clearPreview();
      return;
    }
    code.renderer.renderPreview(code.displayContent.trim(), nodeId, isDark);
  });

  onDestroy(() => code.destroy());

  /** Write the picked language into the opening fence; `language` follows the content. */
  function handleLanguageChange(language: string) {
    code.showLanguageDropdown = false;
    onContentChanged?.({ content: code.content.replace(/^```\w*/, `\`\`\`${language}`) });
  }

  async function handleCopy() {
    try {
      if (typeof window !== 'undefined' && window.navigator?.clipboard) {
        await window.navigator.clipboard.writeText(extractCodeContent(code.content));
        code.copied = true;
        setTimeout(() => {
          code.copied = false;
        }, 2000);
      }
    } catch {
      // Clipboard access may be denied; the button then shows no feedback.
    }
  }

  function handleClickOutside(event: MouseEvent) {
    const element = wrapper();
    if (element && !element.contains(event.target as Node)) {
      code.showLanguageDropdown = false;
    }
  }

  $effect(() => {
    if (code.showLanguageDropdown) {
      document.addEventListener('click', handleClickOutside);
      return () => {
        document.removeEventListener('click', handleClickOutside);
      };
    }
  });
</script>

{#if code.isEditing && code.language === 'mermaid'}
  <div class="mermaid-split-preview">
    {#if code.renderer.previewSvg}
      <div class="mermaid-output mermaid-preview-output" bind:this={code.previewContainer}></div>
    {:else if code.renderer.previewError}
      <div class="mermaid-error mermaid-preview-error">{code.renderer.previewError}</div>
    {:else}
      <div class="code-loading">Rendering…</div>
    {/if}
  </div>
{/if}

{#if code.isEditing}
  <button
    class="code-language-button"
    onmousedown={(e) => {
      e.preventDefault(); // Prevent blur
      e.stopPropagation();
    }}
    onclick={(e) => {
      e.preventDefault();
      e.stopPropagation();
      code.showLanguageDropdown = !code.showLanguageDropdown;
    }}
    type="button"
  >
    {code.language}
  </button>

  {#if code.showLanguageDropdown}
    <div
      class="code-language-dropdown"
      onclick={(e) => e.stopPropagation()}
      role="menu"
      tabindex="-1"
      onkeydown={(e) => {
        if (e.key === 'Escape') {
          code.showLanguageDropdown = false;
        }
      }}
    >
      {#each CODE_LANGUAGES as lang}
        <button
          class="language-option"
          class:selected={lang === code.language}
          onmousedown={(e) => {
            e.preventDefault(); // Prevent blur
          }}
          onclick={(e) => {
            e.preventDefault();
            handleLanguageChange(lang);
          }}
          type="button"
        >
          {lang}
        </button>
      {/each}
    </div>
  {/if}
{/if}

<button
  class="code-copy-button"
  class:copied={code.copied}
  onclick={(e) => {
    e.stopPropagation();
    handleCopy();
  }}
  type="button"
>
  {code.copied ? 'copied!' : 'copy'}
</button>
