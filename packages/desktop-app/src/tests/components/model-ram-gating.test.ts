/**
 * Per-model RAM gating: the settings model cards and the chat model dropdown dim or disable
 * a model when the machine does not meet THAT model's own memory floor, not one flat
 * constant. Both used to share a hardcoded 16 GB, so a machine clearing the small model's
 * floor showed a larger one (32 GB) as usable. Renders the real components.
 */
/* global HTMLButtonElement, HTMLOptionElement */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }),
}));

const { chatModelList, getSystemRamGb } = vi.hoisted(() => ({
  chatModelList: vi.fn(),
  getSystemRamGb: vi.fn(),
}));
vi.mock('$lib/services/tauri-commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('$lib/services/tauri-commands')>()),
  chatModelList,
  getSystemRamGb,
}));

import ModelManager from '$lib/components/settings/model-manager.svelte';
import AiChatModelSelector from '$lib/components/viewers/ai-chat-model-selector.svelte';
import { modelStore } from '$lib/stores/model-store.svelte';
import { settingsStore } from '$lib/stores/settings.svelte';
import { agentStore } from '$lib/stores/agent-store.svelte';
import type { ModelInfo } from '$lib/types/agent-types';
import type { ChatModelEntry } from '$lib/services/tauri-commands';

const E4B = { id: 'gemma-4-e4b-q4km', name: 'Gemma 4 E4B', minGb: 16 };
const BIG = { id: 'gemma-4-26b-a4b-q8', name: 'Gemma 4 26B-A4B', minGb: 32 };

function modelInfo(m: typeof E4B): ModelInfo {
  return {
    id: m.id,
    family: 'gemma4',
    name: m.name,
    filename: '',
    size_bytes: 1024,
    quantization: 'q4',
    url: '',
    sha256: '',
    status: { status: 'not_downloaded' },
    min_memory_gb: m.minGb,
  };
}

function catalogEntry(m: typeof E4B): ChatModelEntry {
  return {
    id: m.id,
    name: m.name,
    backend: 'gguf',
    status: { status: 'ready' },
    sizeBytes: 1024,
    quantization: 'q4',
    minMemoryGb: m.minGb,
  };
}

beforeEach(() => {
  localStorage.clear();
  chatModelList.mockReset().mockResolvedValue([]);
  getSystemRamGb.mockReset().mockResolvedValue(0);
  vi.spyOn(settingsStore, 'loadProviders').mockResolvedValue([]);
  settingsStore.openAiConfigs = [];
  agentStore.agents = [];
});

afterEach(() => {
  cleanup();
  modelStore.reset();
  vi.restoreAllMocks();
});

describe('settings model cards', () => {
  function mountManager(systemRamGb: number) {
    modelStore.reset();
    modelStore.models = [modelInfo(E4B), modelInfo(BIG)];
    modelStore.systemRamGb = systemRamGb;
    const result = render(ModelManager);
    const card = (name: string) =>
      Array.from(result.container.querySelectorAll<HTMLElement>('.model-card')).find((c) =>
        c.textContent?.includes(name)
      ) as HTMLElement;
    const download = (name: string) =>
      card(name).querySelector('button.btn--primary') as HTMLButtonElement;
    const notice = () => result.container.querySelector('.mm-notice--warn');
    return { card, download, notice };
  }

  it('a 20 GB machine clears the 16 GB model but not the 32 GB one', () => {
    const { card, download } = mountManager(20);
    expect(download(E4B.name).disabled).toBe(false);
    expect(card(E4B.name).classList.contains('model-card--dim')).toBe(false);
    expect(download(BIG.name).disabled).toBe(true);
    expect(card(BIG.name).classList.contains('model-card--dim')).toBe(true);
  });

  it('a 48 GB machine clears both', () => {
    const { card, download } = mountManager(48);
    for (const m of [E4B, BIG]) {
      expect(download(m.name).disabled).toBe(false);
      expect(card(m.name).classList.contains('model-card--dim')).toBe(false);
    }
  });

  it('a 12 GB machine clears neither', () => {
    const { card, download } = mountManager(12);
    for (const m of [E4B, BIG]) {
      expect(download(m.name).disabled).toBe(true);
      expect(card(m.name).classList.contains('model-card--dim')).toBe(true);
    }
  });

  it('unknown RAM (0 GB, detection not resolved or failed) never dims a card', () => {
    const { card, download, notice } = mountManager(0);
    for (const m of [E4B, BIG]) {
      expect(download(m.name).disabled).toBe(false);
      expect(card(m.name).classList.contains('model-card--dim')).toBe(false);
    }
    expect(notice()).toBeNull();
  });

  it('the general notice uses the smallest model floor, not a flat constant', () => {
    // 20 GB clears the 16 GB model, so no "machine does not meet requirements" notice.
    expect(mountManager(20).notice()).toBeNull();
  });

  it('the general notice shows only when no model fits, naming the smallest floor', () => {
    const { notice } = mountManager(8);
    expect(notice()?.textContent).toContain('Your machine has 8 GB RAM');
    expect(notice()?.textContent).toContain('at least 16 GB');
  });
});

describe('chat model dropdown', () => {
  async function mountSelector(systemRamGb: number) {
    chatModelList.mockResolvedValue([catalogEntry(E4B), catalogEntry(BIG)]);
    getSystemRamGb.mockResolvedValue(systemRamGb);
    const result = render(AiChatModelSelector, { props: { nodeId: 'chat-1' } });
    const select = (await result.findByLabelText('Select AI model')) as HTMLSelectElement;
    await waitFor(() => expect(select.options.length).toBeGreaterThan(2));
    const option = (id: string) =>
      Array.from(select.options).find((o) => o.value === `native:${id}`) as HTMLOptionElement;
    return { option };
  }

  it('a 20 GB machine can pick the 16 GB model but not the 32 GB one', async () => {
    const { option } = await mountSelector(20);
    expect(option(E4B.id).disabled).toBe(false);
    expect(option(BIG.id).disabled).toBe(true);
    expect(option(BIG.id).textContent).toContain('(requires 32 GB RAM)');
    expect(option(BIG.id).title).toBe('Requires 32 GB RAM (system has 20 GB)');
  });

  it('a 48 GB machine can pick both', async () => {
    const { option } = await mountSelector(48);
    expect(option(E4B.id).disabled).toBe(false);
    expect(option(BIG.id).disabled).toBe(false);
  });

  it('a 12 GB machine can pick neither', async () => {
    const { option } = await mountSelector(12);
    expect(option(E4B.id).disabled).toBe(true);
    expect(option(BIG.id).disabled).toBe(true);
  });

  it('unknown RAM (0 GB) disables nothing', async () => {
    const { option } = await mountSelector(0);
    expect(option(E4B.id).disabled).toBe(false);
    expect(option(BIG.id).disabled).toBe(false);
  });
});
