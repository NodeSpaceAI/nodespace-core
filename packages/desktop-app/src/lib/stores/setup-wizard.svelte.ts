/**
 * Setup Wizard Store
 *
 * Which setup wizard `app-shell.svelte` shows, if any. The shell opens it at
 * launch (the first-launch wizard, or the identity backfill nudge), and
 * Settings → Integrations opens it again on request, so both reach the one
 * instance the shell mounts.
 *
 * Svelte 5 rune store (ADR-049): reactive state lives on the class as `$state`.
 */

/**
 * `first-launch`: setup has not been completed.
 * `identity`: the backfill nudge, the identity step alone.
 * `rerun`: setup run again from Settings, asking about everything the machine
 * could use, including what is already set up or was declined before.
 */
export type SetupWizardMode = 'first-launch' | 'identity' | 'rerun';

class SetupWizardStore {
  mode = $state<SetupWizardMode | null>(null);

  // Called once the wizard closes, so the caller can read what changed.
  #onClosed: (() => void) | null = null;

  /**
   * Open the wizard. A wizard already open stays as it is: it read its mode
   * when it mounted, and its opener is still waiting to hear it closed.
   */
  show(mode: SetupWizardMode, onClosed?: () => void): void {
    if (this.mode) return;
    this.mode = mode;
    this.#onClosed = onClosed ?? null;
  }

  close(): void {
    const onClosed = this.#onClosed;
    this.mode = null;
    this.#onClosed = null;
    onClosed?.();
  }
}

export const setupWizardStore = new SetupWizardStore();
