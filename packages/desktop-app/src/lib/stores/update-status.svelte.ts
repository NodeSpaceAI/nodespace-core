/**
 * App-update status store.
 *
 * The Rust side (`update_check.rs`) checks this build's release source at startup and
 * emits `update://available` only when a newer NodeSpace version exists; it also
 * exposes the `check_for_update_command` for an on-demand / post-reload check. The
 * payload names where to download the update (`download_url`), or `null` when the
 * source names none. This store surfaces that as a dismissible, non-blocking banner
 * (see `update-banner.svelte`).
 *
 * Core installs nothing itself, so with core alone "update" means "open the
 * release download". An app crate may supply an installer (`update_install.rs`):
 * while automatic updates are on, Rust downloads a found update in the background
 * (`update://progress`, banner hidden), announces it once staged
 * (`update://ready`, banner offers "Restart to update"), and reports a failure
 * (`update://failed`, banner shows a short message and the download link).
 * `update_install_state_command` gives the same state after a reload, and whether
 * an installer is supplied, which decides whether Settings shows the toggle.
 *
 * Dismissal is per-version (persisted): dismissing 0.3.0 hides the banner for
 * 0.3.0 but it re-appears when 0.4.0 ships.
 */
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { invoke } from '@tauri-apps/api/core';
import { openUrl } from '$lib/utils/external-links';
import { sharedNodeStore } from '$lib/services/shared-node-store.svelte';
import { createLogger } from '$lib/utils/logger';

const log = createLogger('UpdateStatus');

/** Mirrors the Rust `UPDATE_AVAILABLE_EVENT`. */
export const UPDATE_AVAILABLE_EVENT = 'update://available';
/** Mirror the Rust `update_install` events. */
export const UPDATE_PROGRESS_EVENT = 'update://progress';
export const UPDATE_READY_EVENT = 'update://ready';
export const UPDATE_FAILED_EVENT = 'update://failed';
const DISMISSED_KEY = 'ns:update-dismissed-version';

/** Mirrors the Rust `UpdateStatus` payload. */
export interface UpdateStatus {
  current: string;
  latest: string | null;
  update_available: boolean;
  /** Where the source that found the update sends the user; `null` when it names none. */
  download_url: string | null;
}

/** Where an install the app does itself stands; mirrors the Rust `UpdateInstallView`. */
export type InstallPhase = 'idle' | 'downloading' | 'ready' | 'applying' | 'failed';

export interface UpdateInstallView {
  installer_supplied: boolean;
  automatic: boolean;
  phase: InstallPhase;
  version: string | null;
  message: string | null;
  download_url: string | null;
}

/** What the banner shows: nothing, the download notice, "Restart to update", or a failure. */
export type BannerKind = 'none' | 'available' | 'ready' | 'failed';

/** The longest failure message the banner shows; a longer one is cut with an ellipsis. */
export const FAILURE_MESSAGE_MAX = 160;

/**
 * The persisted dismissal for one banner. The download notice keeps the bare
 * version, as it always has; "Restart to update" and a failure each have their
 * own, so dismissing one does not hide another for the same version.
 */
function dismissalKey(kind: BannerKind, version: string): string {
  return kind === 'available' ? version : `${kind}:${version}`;
}

function readDismissed(): string | null {
  try {
    return typeof localStorage !== 'undefined' ? localStorage.getItem(DISMISSED_KEY) : null;
  } catch {
    return null;
  }
}

class UpdateStore {
  current = $state('');
  latest = $state<string | null>(null);
  available = $state(false);
  /** Where to get the update, as named by the source that found it; `null` when none. */
  downloadUrl = $state<string | null>(null);
  /** The version the user last dismissed (persisted); banner stays hidden for it. */
  dismissedVersion = $state<string | null>(null);
  /** Whether the app crate supplied an installer; Settings shows the toggle only then. */
  installerSupplied = $state(false);
  /** Whether the app installs updates itself: an installer is supplied and the setting is on. */
  automatic = $state(false);
  /** Where an install the app does itself stands. */
  phase = $state<InstallPhase>('idle');
  /** The version the install phase is about. */
  installVersion = $state<string | null>(null);
  /** Why the install failed, when it did. */
  failureMessage = $state<string | null>(null);
  /** Whether "Restart to update" has been clicked and is being applied. */
  restarting = $state(false);
  private unlisten: UnlistenFn | null = null;
  private started = false;

  /**
   * Which banner to show. A failed install shows its failure. While the app
   * installs updates itself, a download in progress shows nothing and a staged
   * update shows "Restart to update". Otherwise, as with core alone, a newer
   * version shows the download notice. Dismissal is per version: a newer
   * version than the one dismissed shows again.
   */
  get banner(): BannerKind {
    if (this.phase === 'failed' && this.installVersion !== null) {
      return this.isDismissed('failed', this.installVersion) ? 'none' : 'failed';
    }
    if (this.automatic && (this.phase === 'downloading' || this.phase === 'applying')) {
      return 'none';
    }
    if (this.automatic && this.phase === 'ready' && this.installVersion !== null) {
      return this.isDismissed('ready', this.installVersion) ? 'none' : 'ready';
    }
    const plain = this.available && this.latest !== null && !this.isDismissed('available', this.latest);
    return plain ? 'available' : 'none';
  }

  private isDismissed(kind: BannerKind, version: string): boolean {
    return this.dismissedVersion === dismissalKey(kind, version);
  }

  /**
   * The installer's failure message as the banner shows it: on one line, and
   * cut to `FAILURE_MESSAGE_MAX` characters. The banner renders it as text.
   */
  get failureText(): string | null {
    const text = this.failureMessage?.replace(/\s+/g, ' ').trim();
    if (!text) return null;
    return text.length > FAILURE_MESSAGE_MAX ? `${text.slice(0, FAILURE_MESSAGE_MAX - 1)}…` : text;
  }

  get showBanner(): boolean {
    return this.banner !== 'none';
  }

  /** The version the banner names. */
  get bannerVersion(): string | null {
    return this.banner === 'ready' || this.banner === 'failed' ? this.installVersion : this.latest;
  }

  /** Whether the update source named a download location to open. */
  get canDownload(): boolean {
    return this.downloadUrl !== null;
  }

  private applyInstall(view: UpdateInstallView): void {
    this.installerSupplied = view.installer_supplied;
    this.automatic = view.automatic;
    this.phase = view.phase;
    this.installVersion = view.version;
    this.failureMessage = view.message;
    if (view.phase === 'failed') this.downloadUrl = view.download_url ?? null;
  }

  private async refreshInstall(): Promise<void> {
    try {
      this.applyInstall(await invoke<UpdateInstallView>('update_install_state_command'));
    } catch (e) {
      log.warn('failed to read the update install state', { error: e });
    }
  }

  private apply(status: UpdateStatus): void {
    this.current = status.current;
    this.latest = status.latest;
    this.available = status.update_available && status.latest !== null;
    this.downloadUrl = status.download_url ?? null;
  }

  /**
   * Subscribe to the startup event and run one on-demand check (so a webview
   * reload after the startup emit still learns of an available update).
   * Idempotent — only the first call wires up.
   */
  async init(): Promise<void> {
    if (this.started) return;
    this.started = true;
    this.dismissedVersion = readDismissed();
    try {
      const unlistens = await Promise.all([
        listen<UpdateStatus>(UPDATE_AVAILABLE_EVENT, (e) => this.apply(e.payload)),
        listen<{ version: string }>(UPDATE_PROGRESS_EVENT, (e) => {
          this.phase = 'downloading';
          this.installVersion = e.payload.version;
        }),
        listen<{ version: string }>(UPDATE_READY_EVENT, (e) => {
          this.phase = 'ready';
          this.installVersion = e.payload.version;
        }),
        listen<{ version: string; message: string; download_url: string | null }>(
          UPDATE_FAILED_EVENT,
          (e) => {
            this.phase = 'failed';
            this.installVersion = e.payload.version;
            this.failureMessage = e.payload.message;
            this.downloadUrl = e.payload.download_url ?? null;
            this.restarting = false;
          }
        )
      ]);
      this.unlisten = () => unlistens.forEach((u) => u());
    } catch (e) {
      log.warn('failed to subscribe to update events', { error: e });
    }
    await this.check();
  }

  /**
   * Run the on-demand check, which also hands a found update to the installer
   * when the app installs updates itself, then read where that install stands.
   */
  async check(): Promise<void> {
    try {
      this.apply(await invoke<UpdateStatus>('check_for_update_command'));
    } catch (e) {
      log.warn('on-demand update check failed', { error: e });
    }
    await this.refreshInstall();
  }

  /**
   * "Restart to update": pending writes are flushed to the daemon first, then
   * the app applies the staged update and quits through its normal quit path;
   * the installer relaunches it. A failure arrives as `update://failed` and the
   * app keeps running.
   */
  async restartToUpdate(): Promise<void> {
    this.restarting = true;
    try {
      await sharedNodeStore.flushAllPending();
    } catch (e) {
      log.warn('flushing pending writes before the update failed', { error: e });
    }
    try {
      await invoke('apply_update_command');
    } catch (e) {
      log.warn('applying the update failed', { error: e });
      this.restarting = false;
      await this.refreshInstall();
    }
  }

  /**
   * Turn automatic updates on or off (saved by the app). Turning them on checks
   * again, so a found update starts downloading.
   */
  async setAutomatic(on: boolean): Promise<void> {
    try {
      await invoke('set_automatic_updates_command', { enabled: on });
    } catch (e) {
      log.warn('failed to save the automatic updates setting', { error: e });
      return;
    }
    this.automatic = on;
    if (on) await this.check();
  }

  /** Persist a per-version dismissal and hide the banner for the version it names. */
  dismiss(): void {
    const version = this.bannerVersion;
    if (!version || this.banner === 'none') return;
    const key = dismissalKey(this.banner, version);
    try {
      localStorage?.setItem(DISMISSED_KEY, key);
    } catch (e) {
      log.warn('failed to persist update dismissal', { error: e });
    }
    this.dismissedVersion = key;
  }

  /**
   * Open the download location the update source named. Does nothing when the
   * source named none. The location is data from
   * the source, so one the browser opener rejects is logged rather than thrown.
   */
  async download(): Promise<void> {
    if (this.downloadUrl === null) {
      log.warn('download requested but the update source named no download location');
      return;
    }
    try {
      await openUrl(this.downloadUrl);
    } catch (e) {
      log.warn('failed to open the update download location', { error: e });
    }
  }

  stop(): void {
    this.unlisten?.();
    this.unlisten = null;
    this.started = false;
  }
}

export const updateStatus = new UpdateStore();
