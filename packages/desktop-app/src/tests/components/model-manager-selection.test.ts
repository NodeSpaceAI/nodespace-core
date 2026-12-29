/**
 * Settings "Default model" picker: renders the real ModelManager and drives its <select>.
 * What the picker offers is the ready local models and one row per configured remote
 * provider; the saved default is shown selected again on the next visit, and a model name
 * with colons ("llama3.1:8b") must come back as the same row, not as "None".
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }),
}));

const { chatModelList } = vi.hoisted(() => ({ chatModelList: vi.fn() }));
vi.mock('$lib/services/tauri-commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('$lib/services/tauri-commands')>()),
  chatModelList,
}));

import ModelManager from '$lib/components/settings/model-manager.svelte';
import { modelStore } from '$lib/stores/model-store.svelte';
import {
  settingsStore,
  getDefaultModelSelection,
  saveDefaultModelSelection,
} from '$lib/stores/settings.svelte';
import type { ModelInfo } from '$lib/types/agent-types';
import type { ProviderConfig } from '$lib/types';

function localModel(id: string, name: string, status: 'ready' | 'not_downloaded'): ModelInfo {
  return {
    id,
    family: 'gemma4',
    name,
    filename: '',
    size_bytes: 1024,
    quantization: 'q4',
    url: '',
    sha256: '',
    status: { status },
    min_memory_gb: 0,
  };
}

function provider(id: string, name: string, model: string): ProviderConfig {
  return { id, name, base_url: 'http://localhost:1/v1', api_key: '', model, routing_ok: {} };
}

async function mountPicker(providers: ProviderConfig[] = []) {
  vi.spyOn(settingsStore, 'loadProviders').mockResolvedValue(providers);
  settingsStore.openAiConfigs = providers;
  const result = render(ModelManager);
  const select = (await waitFor(() => {
    const el = result.container.querySelector('select.form-select');
    if (!el) throw new Error('default model picker not shown');
    return el;
  })) as HTMLSelectElement;
  return { ...result, select };
}

async function choose(select: HTMLSelectElement, value: string): Promise<void> {
  select.value = value;
  await fireEvent.change(select);
}

describe('ModelManager default model picker', () => {
  beforeEach(() => {
    localStorage.clear();
    chatModelList.mockReset().mockResolvedValue([]);
    modelStore.reset();
    modelStore.models = [
      localModel('gemma-4-e4b-q4km', 'Gemma 4 E4B', 'ready'),
      localModel('not-yet', 'Not Downloaded', 'not_downloaded'),
    ];
  });

  afterEach(() => {
    cleanup();
    modelStore.reset();
    localStorage.clear();
    vi.restoreAllMocks();
  });

  it('offers ready local models and configured providers, not models still to download', async () => {
    const { select } = await mountPicker([provider('abc-123', 'Local LLM', 'qwen')]);

    const options = Array.from(select.options).map((o) => [o.value, o.textContent?.trim()]);
    expect(options).toEqual([
      ['', 'None'],
      ['native:gemma-4-e4b-q4km', 'Local — Gemma 4 E4B'],
      ['openai-compat:abc-123:qwen', 'Local LLM · qwen'],
    ]);
  });

  it('saves a chosen local model as the default', async () => {
    const { select } = await mountPicker();

    await choose(select, 'native:gemma-4-e4b-q4km');

    expect(getDefaultModelSelection()).toEqual({ provider: 'native', modelId: 'gemma-4-e4b-q4km' });
  });

  it('saves a remote model whose name has colons with the config id before the first colon', async () => {
    const { select } = await mountPicker([provider('abc-123', 'Ollama', 'llama3.1:8b')]);

    await choose(select, 'openai-compat:abc-123:llama3.1:8b');

    expect(getDefaultModelSelection()).toEqual({
      provider: 'openai-compat',
      modelId: 'openai-compat:abc-123:llama3.1:8b',
      configId: 'abc-123',
    });
  });

  it('shows a saved native default selected when the settings open again', async () => {
    saveDefaultModelSelection({ provider: 'native', modelId: 'gemma-4-e4b-q4km' });
    const { select } = await mountPicker();
    expect(select.value).toBe('native:gemma-4-e4b-q4km');
  });

  it('shows a saved remote default with colons in its model name selected, not "None"', async () => {
    saveDefaultModelSelection({
      provider: 'openai-compat',
      modelId: 'openai-compat:abc-123:llama3.1:8b',
      configId: 'abc-123',
    });
    const { select } = await mountPicker([provider('abc-123', 'Ollama', 'llama3.1:8b')]);
    expect(select.value).toBe('openai-compat:abc-123:llama3.1:8b');
  });

  it('chosen and re-opened defaults are the same selection', async () => {
    const providers = [provider('abc-123', 'Ollama', 'llama3.1:8b')];
    const first = await mountPicker(providers);
    await choose(first.select, 'openai-compat:abc-123:llama3.1:8b');
    cleanup();

    const second = await mountPicker(providers);
    expect(second.select.value).toBe('openai-compat:abc-123:llama3.1:8b');
  });

  it('choosing "None" clears the saved default', async () => {
    saveDefaultModelSelection({ provider: 'native', modelId: 'gemma-4-e4b-q4km' });
    const { select } = await mountPicker();

    await choose(select, '');

    expect(getDefaultModelSelection()).toBeNull();
  });
});
