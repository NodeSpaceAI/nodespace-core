/**
 * Unit tests for ModelStore - model catalog, downloads, loading
 */

import { describe, it, expect, beforeEach, vi, afterEach } from 'vitest';
import { modelStore, formatBytes } from '$lib/stores/model-store.svelte';
import * as tauriCommands from '$lib/services/tauri-commands';

// Mock the logger
vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({
    debug: vi.fn(),
    info: vi.fn(),
    warn: vi.fn(),
    error: vi.fn(),
  }),
}));

interface MockTauriEvent<T = unknown> {
  payload: T;
}

const mockEventListeners = new Map<string, (event: MockTauriEvent) => void>();

function emitTauriEvent(eventName: string, payload: unknown) {
  const handler = mockEventListeners.get(eventName);
  if (handler) {
    handler({ payload });
  }
}

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (eventName: string, handler: (event: MockTauriEvent) => void) => {
    mockEventListeners.set(eventName, handler);
    return () => {
      mockEventListeners.delete(eventName);
    };
  }),
}));

function mockTauriEnvironment(isTauri: boolean) {
  interface WindowWithTauri extends Window {
    __TAURI__?: Record<string, unknown>;
    __TAURI_INTERNALS__?: Record<string, unknown>;
  }
  if (isTauri) {
    (window as WindowWithTauri).__TAURI_INTERNALS__ = {};
  } else {
    // Clear BOTH markers `isTauri()` checks. Under vitest's `forks` pool the
    // environment is reused across test files, so another file that set either
    // marker (and didn't clear it) would otherwise leak into these mock-path
    // tests and flip them onto the Tauri branch — the cause of the parallel-suite
    // flakiness where refreshModels()/downloadModel() take the unmocked Tauri path.
    delete (window as WindowWithTauri).__TAURI__;
    delete (window as WindowWithTauri).__TAURI_INTERNALS__;
  }
}


type CatalogStatus = tauriCommands.ChatModelStatus['status'];

/**
 * A stand-in for the daemon's model catalog behind the Tauri commands: it keeps each
 * model's status, answers `chat_model_list` from it and changes it the way the real
 * commands do, so the store is checked against what the daemon reports.
 */
const daemon = {
  entries: [] as tauriCommands.ChatModelEntry[],
  ramGb: 16,
  calls: [] as string[],

  reset() {
    this.calls = [];
    this.ramGb = 16;
    this.entries = [
      this.entry('model-a', 'Model A', 'not_downloaded'),
      this.entry('model-b', 'Model B', 'not_downloaded'),
      {
        ...this.entry('remote-1', 'Remote model', 'ready'),
        backend: 'openai-compat'
      }
    ];
  },

  entry(id: string, name: string, status: CatalogStatus): tauriCommands.ChatModelEntry {
    return {
      id,
      name,
      backend: 'gguf',
      status: { status },
      sizeBytes: 1_000_000,
      quantization: 'Q4_K_M',
      minMemoryGb: 4
    };
  },

  setStatus(id: string, status: CatalogStatus) {
    this.entries = this.entries.map((e) => (e.id === id ? { ...e, status: { status } } : e));
  },

  install() {
    this.reset();
    vi.spyOn(tauriCommands, 'chatModelList').mockImplementation(async () => {
      this.calls.push('list');
      return this.entries.map((e) => ({ ...e }));
    });
    vi.spyOn(tauriCommands, 'getSystemRamGb').mockImplementation(async () => this.ramGb);
    vi.spyOn(tauriCommands, 'chatModelDownload').mockImplementation(async (id) => {
      this.calls.push(`download:${id}`);
      this.setStatus(id, 'ready');
    });
    vi.spyOn(tauriCommands, 'chatModelCancelDownload').mockImplementation(async (id) => {
      this.calls.push(`cancel:${id}`);
    });
    vi.spyOn(tauriCommands, 'chatModelLoad').mockImplementation(async (id) => {
      this.calls.push(`load:${id}`);
      this.entries = this.entries.map((e) =>
        e.status.status === 'loaded' ? { ...e, status: { status: 'ready' } } : e
      );
      this.setStatus(id, 'loaded');
    });
    vi.spyOn(tauriCommands, 'chatModelUnload').mockImplementation(async () => {
      this.calls.push('unload');
      this.entries = this.entries.map((e) =>
        e.status.status === 'loaded' ? { ...e, status: { status: 'ready' } } : e
      );
    });
    vi.spyOn(tauriCommands, 'chatModelDelete').mockImplementation(async (id) => {
      this.calls.push(`delete:${id}`);
      this.setStatus(id, 'not_downloaded');
    });
  }
};

function statusOf(id: string): string | undefined {
  return modelStore.models.find((m) => m.id === id)?.status.status;
}

describe('ModelStore', () => {
  beforeEach(() => {
    modelStore.reset();
    // Establish the non-Tauri (mock) environment deterministically so these tests
    // don't depend on the absence of Tauri globals a prior test file may have left
    // on the shared window. The Tauri sub-block below opts back into Tauri mode.
    mockTauriEnvironment(false);
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  describe('Initial State', () => {
    it('starts with empty models', () => {
      expect(modelStore.models).toEqual([]);
    });

    it('starts with no download progress', () => {
      expect(modelStore.downloadProgress).toEqual({});
    });

    it('starts with no loaded model', () => {
      expect(modelStore.loadedModelId).toBeNull();
    });

    it('reports no downloaded models', () => {
      expect(modelStore.hasDownloadedModel).toBe(false);
    });
  });

  describe('refreshModels (Tauri)', () => {
    beforeEach(() => {
      mockTauriEnvironment(true);
      mockEventListeners.clear();
      daemon.install();
    });

    afterEach(() => {
      mockTauriEnvironment(false);
    });

    it('lists only the built-in models and drops remotely served ones', async () => {
      await modelStore.refreshModels();

      expect(modelStore.models.map((m) => m.id)).toEqual(['model-a', 'model-b']);
    });

    it('adapts a catalog entry to the store shape', async () => {
      await modelStore.refreshModels();

      expect(modelStore.models[0]).toMatchObject({
        id: 'model-a',
        name: 'Model A',
        family: 'gemma4',
        size_bytes: 1_000_000,
        quantization: 'Q4_K_M',
        min_memory_gb: 4,
        status: { status: 'not_downloaded' }
      });
    });

    it('takes the system memory from the daemon', async () => {
      daemon.ramGb = 32;

      await modelStore.refreshModels();

      expect(modelStore.systemRamGb).toBe(32);
    });

    it('reports the loaded model the daemon says is loaded', async () => {
      daemon.setStatus('model-b', 'loaded');

      await modelStore.refreshModels();

      expect(modelStore.loadedModelId).toBe('model-b');
      expect(modelStore.loadedModel?.id).toBe('model-b');
      expect(modelStore.hasDownloadedModel).toBe(true);
    });

    it('is loading while the daemon answers and not afterwards', async () => {
      let answer: (entries: tauriCommands.ChatModelEntry[]) => void = () => {};
      vi.spyOn(tauriCommands, 'chatModelList').mockImplementation(
        () => new Promise((resolve) => (answer = resolve))
      );

      const promise = modelStore.refreshModels();
      expect(modelStore.isLoading).toBe(true);
      answer(daemon.entries);
      await promise;

      expect(modelStore.isLoading).toBe(false);
    });

    it('falls back to a usable catalog and stops loading when the daemon cannot be reached', async () => {
      vi.spyOn(tauriCommands, 'chatModelList').mockRejectedValue(new Error('daemon down'));

      await modelStore.refreshModels();

      expect(modelStore.isLoading).toBe(false);
      expect(modelStore.models.length).toBeGreaterThan(0);
      expect(modelStore.models.every((m) => m.status.status === 'not_downloaded')).toBe(true);
    });

    it('keeps the models it already has when a later refresh fails', async () => {
      await modelStore.refreshModels();
      vi.spyOn(tauriCommands, 'chatModelList').mockRejectedValue(new Error('daemon down'));

      await modelStore.refreshModels();

      expect(modelStore.models.map((m) => m.id)).toEqual(['model-a', 'model-b']);
    });
  });

  describe('downloadModel (Tauri)', () => {
    beforeEach(async () => {
      mockTauriEnvironment(true);
      mockEventListeners.clear();
      daemon.install();
      await modelStore.refreshModels();
    });

    afterEach(() => {
      mockTauriEnvironment(false);
    });

    it('starts the download for the model and ends ready once the daemon reports it', async () => {
      await modelStore.downloadModel('model-a');

      expect(daemon.calls).toContain('download:model-a');
      expect(statusOf('model-a')).toBe('ready');
      expect(statusOf('model-b')).toBe('not_downloaded');
      expect(modelStore.hasDownloadedModel).toBe(true);
    });

    it('shows progress from the daemon events for its own model only, then clears it', async () => {
      let finish: () => void = () => {};
      vi.spyOn(tauriCommands, 'chatModelDownload').mockImplementation(
        () => new Promise<void>((resolve) => (finish = resolve))
      );

      const promise = modelStore.downloadModel('model-a');
      await vi.waitFor(() =>
        expect(mockEventListeners.has('model://download-progress')).toBe(true)
      );
      expect(statusOf('model-a')).toBe('downloading');

      emitTauriEvent('model://download-progress', {
        model_id: 'model-b',
        bytes_downloaded: 900_000,
        bytes_total: 1_000_000
      });
      expect(modelStore.downloadProgress).toEqual({});

      emitTauriEvent('model://download-progress', {
        model_id: 'model-a',
        bytes_downloaded: 250_000,
        bytes_total: 1_000_000
      });
      expect(modelStore.downloadProgress).toEqual({ 'model-a': 25 });
      expect(modelStore.models[0].status).toEqual({
        status: 'downloading',
        progress_pct: 25,
        bytes_downloaded: 250_000,
        bytes_total: 1_000_000
      });

      finish();
      await promise;
      expect(modelStore.downloadProgress).toEqual({});
    });

    it('puts the model in the error state with the daemon message when the download fails', async () => {
      vi.spyOn(tauriCommands, 'chatModelDownload').mockRejectedValue(new Error('disk full'));

      await modelStore.downloadModel('model-a');

      expect(modelStore.models[0].status).toEqual({ status: 'error', message: 'disk full' });
      expect(modelStore.downloadProgress).toEqual({});
    });

    it('lets a model in the error state be downloaded again', async () => {
      vi.spyOn(tauriCommands, 'chatModelDownload').mockRejectedValueOnce(new Error('disk full'));
      await modelStore.downloadModel('model-a');
      expect(statusOf('model-a')).toBe('error');
      daemon.setStatus('model-a', 'not_downloaded');

      await modelStore.downloadModel('model-a');

      expect(statusOf('model-a')).toBe('ready');
    });

    it('ignores a download of a model that is already downloaded', async () => {
      await modelStore.downloadModel('model-a');
      const downloads = () => daemon.calls.filter((c) => c === 'download:model-a').length;
      expect(downloads()).toBe(1);

      await modelStore.downloadModel('model-a');

      expect(downloads()).toBe(1);
    });

    it('ignores a download of a model it does not know', async () => {
      await modelStore.downloadModel('unknown');

      expect(daemon.calls.filter((c) => c.startsWith('download'))).toEqual([]);
    });

    it('stops listening for daemon events once the download has ended', async () => {
      await modelStore.downloadModel('model-a');

      expect(mockEventListeners.size).toBe(0);
    });
  });

  describe('cancelDownload (Tauri)', () => {
    beforeEach(async () => {
      mockTauriEnvironment(true);
      daemon.install();
      await modelStore.refreshModels();
    });

    afterEach(() => {
      mockTauriEnvironment(false);
    });

    it('asks the daemon to cancel that model', async () => {
      modelStore.cancelDownload('model-a');
      await Promise.resolve();

      expect(daemon.calls).toEqual(['list', 'cancel:model-a']);
    });

    it('survives the daemon failing to cancel', async () => {
      vi.spyOn(tauriCommands, 'chatModelCancelDownload').mockRejectedValue(new Error('gone'));

      expect(() => modelStore.cancelDownload('model-a')).not.toThrow();
      await Promise.resolve();
    });
  });

  describe('loadModel (Tauri)', () => {
    beforeEach(async () => {
      mockTauriEnvironment(true);
      daemon.install();
      daemon.setStatus('model-a', 'ready');
      daemon.setStatus('model-b', 'ready');
      await modelStore.refreshModels();
    });

    afterEach(() => {
      mockTauriEnvironment(false);
    });

    it('loads a ready model and reflects what the daemon reports afterwards', async () => {
      await modelStore.loadModel('model-a');

      expect(daemon.calls).toContain('load:model-a');
      expect(modelStore.loadedModelId).toBe('model-a');
      expect(statusOf('model-a')).toBe('loaded');
    });

    it('unloads the loaded model first when another one is loaded', async () => {
      await modelStore.loadModel('model-a');
      daemon.calls.length = 0;

      await modelStore.loadModel('model-b');

      expect(daemon.calls.filter((c) => c !== 'list')).toEqual(['unload', 'load:model-b']);
      expect(modelStore.loadedModelId).toBe('model-b');
      expect(statusOf('model-a')).toBe('ready');
      expect(statusOf('model-b')).toBe('loaded');
    });

    it('does not load a model that is not ready', async () => {
      daemon.setStatus('model-b', 'not_downloaded');
      await modelStore.refreshModels();

      await modelStore.loadModel('model-b');

      expect(daemon.calls.some((c) => c.startsWith('load:'))).toBe(false);
      expect(modelStore.loadedModelId).toBeNull();
    });

    it('does not load a model it does not know', async () => {
      await modelStore.loadModel('unknown');

      expect(daemon.calls.some((c) => c.startsWith('load:'))).toBe(false);
    });

    it('rethrows a failed load and leaves nothing loaded', async () => {
      vi.spyOn(tauriCommands, 'chatModelLoad').mockRejectedValue(new Error('out of memory'));

      await expect(modelStore.loadModel('model-a')).rejects.toThrow('out of memory');

      expect(modelStore.loadedModelId).toBeNull();
      expect(statusOf('model-a')).toBe('ready');
    });
  });

  describe('unloadModel (Tauri)', () => {
    beforeEach(async () => {
      mockTauriEnvironment(true);
      daemon.install();
      daemon.setStatus('model-a', 'loaded');
      await modelStore.refreshModels();
    });

    afterEach(() => {
      mockTauriEnvironment(false);
    });

    it('unloads the current model and shows it as ready again', async () => {
      expect(modelStore.loadedModelId).toBe('model-a');

      await modelStore.unloadModel();

      expect(daemon.calls).toContain('unload');
      expect(modelStore.loadedModelId).toBeNull();
      expect(statusOf('model-a')).toBe('ready');
    });

    it('does nothing when no model is loaded', async () => {
      daemon.setStatus('model-a', 'ready');
      await modelStore.refreshModels();
      daemon.calls.length = 0;

      await modelStore.unloadModel();

      expect(daemon.calls).toEqual([]);
    });

    it('keeps the model loaded when the daemon fails to unload it', async () => {
      vi.spyOn(tauriCommands, 'chatModelUnload').mockRejectedValue(new Error('busy'));

      await modelStore.unloadModel();

      expect(modelStore.loadedModelId).toBe('model-a');
    });
  });

  describe('deleteModel (Tauri)', () => {
    beforeEach(async () => {
      mockTauriEnvironment(true);
      daemon.install();
      daemon.setStatus('model-a', 'loaded');
      daemon.setStatus('model-b', 'ready');
      await modelStore.refreshModels();
    });

    afterEach(() => {
      mockTauriEnvironment(false);
    });

    it('deletes a downloaded model and shows it as not downloaded', async () => {
      await modelStore.deleteModel('model-b');

      expect(daemon.calls).toContain('delete:model-b');
      expect(statusOf('model-b')).toBe('not_downloaded');
      expect(statusOf('model-a')).toBe('loaded');
    });

    it('unloads a loaded model before deleting it', async () => {
      daemon.calls.length = 0;

      await modelStore.deleteModel('model-a');

      expect(daemon.calls.filter((c) => c !== 'list')).toEqual(['unload', 'delete:model-a']);
      expect(modelStore.loadedModelId).toBeNull();
      expect(statusOf('model-a')).toBe('not_downloaded');
    });

    it('leaves the model as it was when the daemon fails to delete it', async () => {
      vi.spyOn(tauriCommands, 'chatModelDelete').mockRejectedValue(new Error('in use'));

      await modelStore.deleteModel('model-b');

      expect(statusOf('model-b')).toBe('ready');
    });
  });

  describe('downloadModel via Tauri (download-ready event)', () => {
    beforeEach(() => {
      mockTauriEnvironment(true);
      mockEventListeners.clear();
      daemon.install();
    });

    afterEach(() => {
      mockTauriEnvironment(false);
    });

    it('transitions status to ready as soon as the download-ready event fires, without waiting on chatModelDownload to resolve', async () => {
      let promise = modelStore.refreshModels();
      await promise;

      const modelId = modelStore.models[0].id;

      // Simulate the daemon hanging: chatModelDownload's
      // returned promise never resolves because a stale progress-callback
      // sender keeps the gRPC stream open. The regression fix is that the
      // ready event alone -- independent of that promise -- must flip the
      // status to "ready".
      let resolveDownload: () => void = () => {};
      vi.spyOn(tauriCommands, 'chatModelDownload').mockImplementation(
        () =>
          new Promise<void>((resolve) => {
            resolveDownload = resolve;
          })
      );

      promise = modelStore.downloadModel(modelId);
      await vi.waitFor(() => {
        expect(mockEventListeners.has('model://download-ready')).toBe(true);
      });

      emitTauriEvent('model://download-ready', { model_id: modelId });

      const model = modelStore.models.find((m) => m.id === modelId);
      expect(model!.status.status).toBe('ready');

      // Clean up the still-pending downloadModel() call so it doesn't leak
      // into other tests.
      resolveDownload();
      await promise;
    });

    it('hides the Cancel affordance once status flips to ready via the download-ready event', async () => {
      const promise = modelStore.refreshModels();
      await promise;

      const modelId = modelStore.models[0].id;

      vi.spyOn(tauriCommands, 'chatModelDownload').mockImplementation(
        () => new Promise<void>(() => {})
      );

      void modelStore.downloadModel(modelId);
      await vi.waitFor(() => {
        expect(mockEventListeners.has('model://download-ready')).toBe(true);
      });

      expect(modelStore.models.find((m) => m.id === modelId)!.status.status).toBe('downloading');

      emitTauriEvent('model://download-ready', { model_id: modelId });

      // The Cancel button in model-manager.svelte is rendered purely from
      // `status.status === 'downloading'`, so once status flips to "ready"
      // the button is gone without any separate UI-side fix.
      expect(modelStore.models.find((m) => m.id === modelId)!.status.status).toBe('ready');
    });
  });

  describe('reset', () => {
    it('clears models, progress, loaded model, loading flag and memory', async () => {
      mockTauriEnvironment(true);
      daemon.install();
      daemon.setStatus('model-a', 'loaded');
      await modelStore.refreshModels();
      expect(modelStore.models.length).toBe(2);
      expect(modelStore.systemRamGb).toBe(16);
      mockTauriEnvironment(false);

      modelStore.reset();

      expect(modelStore.models).toEqual([]);
      expect(modelStore.downloadProgress).toEqual({});
      expect(modelStore.loadedModelId).toBeNull();
      expect(modelStore.isLoading).toBe(false);
      expect(modelStore.systemRamGb).toBe(0);
    });
  });
});

describe('formatBytes', () => {
  it('formats bytes', () => {
    expect(formatBytes(500)).toBe('500 B');
  });

  it('formats kilobytes', () => {
    expect(formatBytes(1536)).toBe('1.5 KB');
  });

  it('formats megabytes', () => {
    expect(formatBytes(1_572_864)).toBe('1.5 MB');
  });

  it('formats gigabytes', () => {
    expect(formatBytes(4_920_000_000)).toBe('4.6 GB');
  });
});
