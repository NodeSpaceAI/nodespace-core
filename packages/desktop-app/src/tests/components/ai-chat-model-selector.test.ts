/**
 * AiChatModelSelector: renders the real dropdown and drives it through its
 * <select>. Covers what each choice emits through onSelect and which options
 * the user is offered (local models, remote endpoints, terminal agents).
 */

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup, fireEvent, waitFor } from '@testing-library/svelte';
import { tick } from 'svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }),
}));

const { chatModelList, getSystemRamGb, openSettings } = vi.hoisted(() => ({
  chatModelList: vi.fn(),
  getSystemRamGb: vi.fn(),
  openSettings: vi.fn(),
}));

vi.mock('$lib/services/tauri-commands', async (importOriginal) => ({
  ...(await importOriginal<typeof import('$lib/services/tauri-commands')>()),
  chatModelList,
  getSystemRamGb,
}));
vi.mock('$lib/utils/open-settings', () => ({ openSettings }));

import AiChatModelSelector, {
  type ModelSelection,
} from '$lib/components/viewers/ai-chat-model-selector.svelte';
import { agentStore } from '$lib/stores/agent-store.svelte';
import { settingsStore } from '$lib/stores/settings.svelte';
import type { ChatModelEntry } from '$lib/services/tauri-commands';
import type { AcpAgentInfo } from '$lib/types/agent-types';
import type { ProviderConfig } from '$lib/types';

function nativeModel(id: string, name: string, minMemoryGb = 0): ChatModelEntry {
  return {
    id,
    name,
    backend: 'gguf',
    status: { status: 'ready' },
    sizeBytes: 1,
    quantization: 'q4',
    minMemoryGb,
  };
}

function agent(id: string, name: string, available: boolean): AcpAgentInfo {
  return {
    id,
    name,
    binary: id,
    args: [],
    auth_method: { method: 'agent_managed' },
    available,
  };
}

function provider(id: string, name: string, model: string): ProviderConfig {
  return { id, name, base_url: 'http://localhost:1/v1', api_key: '', model, routing_ok: {} };
}

async function mountSelector(
  props: { currentValue?: string; onSelect?: (s: ModelSelection) => void } = {}
) {
  const result = render(AiChatModelSelector, { props: { nodeId: 'chat-1', ...props } });
  const select = (await result.findByLabelText('Select AI model')) as HTMLSelectElement;
  return { ...result, select };
}

async function choose(select: HTMLSelectElement, value: string): Promise<void> {
  select.value = value;
  await fireEvent.change(select);
}

function optionValues(select: HTMLSelectElement): string[] {
  return Array.from(select.options).map((o) => o.value);
}

describe('AiChatModelSelector', () => {
  beforeEach(() => {
    chatModelList.mockReset().mockResolvedValue([]);
    getSystemRamGb.mockReset().mockResolvedValue(64);
    openSettings.mockReset();
    vi.spyOn(settingsStore, 'loadProviders').mockResolvedValue([]);
    settingsStore.openAiConfigs = [];
    agentStore.agents = [agent('claude-code', 'Claude Code', true)];
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    agentStore.agents = [];
    settingsStore.openAiConfigs = [];
  });

  describe('what a choice emits', () => {
    it('a terminal agent emits provider "pty" with the agent id as the model id', async () => {
      const onSelect = vi.fn();
      const { select } = await mountSelector({ onSelect });

      await choose(select, 'pty:claude-code');

      expect(onSelect).toHaveBeenCalledTimes(1);
      expect(onSelect).toHaveBeenCalledWith({ provider: 'pty', modelId: 'claude-code' });
    });

    it('a local model emits provider "native" with the id after the prefix', async () => {
      chatModelList.mockResolvedValue([nativeModel('gemma-4-e4b-q4km', 'Gemma 4 E4B')]);
      const onSelect = vi.fn();
      const { select } = await mountSelector({ onSelect });

      await choose(select, 'native:gemma-4-e4b-q4km');

      expect(onSelect).toHaveBeenCalledWith({ provider: 'native', modelId: 'gemma-4-e4b-q4km' });
    });

    it('a remote endpoint emits the full daemon id and the config id', async () => {
      vi.mocked(settingsStore.loadProviders).mockResolvedValue([
        provider('abc-123', 'Local LLM', 'qwen'),
      ]);
      const onSelect = vi.fn();
      const { select } = await mountSelector({ onSelect });

      await choose(select, 'openai-compat:abc-123:qwen');

      expect(onSelect).toHaveBeenCalledWith({
        provider: 'openai-compat',
        modelId: 'openai-compat:abc-123:qwen',
        configId: 'abc-123',
      });
    });

    it('takes the config id up to the first colon when the model name has colons', async () => {
      vi.mocked(settingsStore.loadProviders).mockResolvedValue([
        provider('abc-123', 'Ollama', 'llama3.1:8b'),
      ]);
      const onSelect = vi.fn();
      const { select } = await mountSelector({ onSelect });

      await choose(select, 'openai-compat:abc-123:llama3.1:8b');

      expect(onSelect).toHaveBeenCalledWith({
        provider: 'openai-compat',
        modelId: 'openai-compat:abc-123:llama3.1:8b',
        configId: 'abc-123',
      });
    });

    it('"Set up…" opens the AI models settings, emits nothing and restores the current value', async () => {
      chatModelList.mockResolvedValue([nativeModel('gemma-4-e4b-q4km', 'Gemma 4 E4B')]);
      const onSelect = vi.fn();
      const { select } = await mountSelector({
        currentValue: 'native:gemma-4-e4b-q4km',
        onSelect,
      });

      await choose(select, '__setup__');

      expect(openSettings).toHaveBeenCalledWith('ai-models');
      expect(onSelect).not.toHaveBeenCalled();
      expect(select.value).toBe('native:gemma-4-e4b-q4km');
    });
  });

  describe('which options are offered', () => {
    it('lists terminal agents but leaves out the in-process "local:" agents', async () => {
      agentStore.agents = [
        agent('local:gemma-4-e4b-q4km', 'Gemma 4 E4B Instruct Q4_K_M', true),
        agent('claude-code', 'Claude Code', true),
        agent('antigravity', 'Antigravity CLI', false),
      ];
      const { select } = await mountSelector();

      const values = optionValues(select);
      expect(values).toContain('pty:claude-code');
      expect(values).toContain('pty:antigravity');
      expect(values).not.toContain('pty:local:gemma-4-e4b-q4km');
    });

    it('shows an uninstalled terminal agent disabled and labelled, not hidden', async () => {
      agentStore.agents = [
        agent('claude-code', 'Claude Code', true),
        agent('antigravity', 'Antigravity CLI', false),
      ];
      const { select } = await mountSelector();

      const missing = Array.from(select.options).find((o) => o.value === 'pty:antigravity');
      expect(missing?.disabled).toBe(true);
      expect(missing?.textContent).toContain('Antigravity CLI (not installed)');
      const present = Array.from(select.options).find((o) => o.value === 'pty:claude-code');
      expect(present?.disabled).toBe(false);
    });

    it('offers no terminal agent section when none is installed', async () => {
      agentStore.agents = [agent('antigravity', 'Antigravity CLI', false)];
      const { select } = await mountSelector();

      expect(optionValues(select).some((v) => v.startsWith('pty:'))).toBe(false);
    });

    it('offers one option per configured remote provider', async () => {
      vi.mocked(settingsStore.loadProviders).mockResolvedValue([
        provider('abc-123', 'Local LLM', 'qwen'),
      ]);
      const { select } = await mountSelector();

      const option = Array.from(select.options).find(
        (o) => o.value === 'openai-compat:abc-123:qwen'
      );
      expect(option?.textContent?.trim()).toBe('Local LLM · qwen');
    });

    it('waits for the model list before showing the dropdown', async () => {
      let resolveList: (list: ChatModelEntry[]) => void = () => {};
      chatModelList.mockReturnValue(new Promise((r) => (resolveList = r)));
      const result = render(AiChatModelSelector, { props: { nodeId: 'chat-1' } });
      await tick();
      expect(result.queryByLabelText('Select AI model')).toBeNull();
      expect(result.getByText('Loading…')).toBeTruthy();

      resolveList([]);
      await waitFor(() => expect(result.getByLabelText('Select AI model')).toBeTruthy());
    });
  });
});
