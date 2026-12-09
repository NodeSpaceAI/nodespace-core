<script lang="ts">
  import { onMount } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { createLogger } from '$lib/utils/logger';
  import { toError } from '$lib/types/errors';
  import { focusTrap } from '$lib/actions/focus-trap';
  import { coreModal } from '$lib/actions/core-modal';
  import { splitFullName } from '$lib/utils/split-full-name';
  import { displayAgentName, formatAgentList } from '$lib/utils/agent-names';
  import type { DesktopClientStatus } from '$lib/types/desktop-client';

  const log = createLogger('OnboardingWizard');

  let {
    open = false,
    onClose,
    identityOnly = false,
    rerun = false,
  }: {
    open: boolean;
    onClose: () => void;
    /**
     * Backfill nudge: an already-onboarded install whose seeded
     * local person is still blank gets ONLY the identity step (no
     * path/skill/summary) — a lightweight, dismissible one-time reminder
     * rather than re-running the whole first-launch wizard.
     */
    identityOnly?: boolean;
    /**
     * Setup run again from Settings after it was completed. It asks about
     * everything the machine could use: it says so for an integration that is
     * already set up, and asks again about a desktop client the user declined
     * before, since asking for setup again is a fresh ask.
     */
    rerun?: boolean;
  } = $props();

  // ── types ──────────────────────────────────────────────────────────────────

  type WizardStep = 'identity' | 'path' | 'skill' | 'desktop' | 'summary';

  interface OnboardingStatus {
    completed: boolean;
    pathConfigured: boolean;
    skillConfigured: boolean;
    /** `nodespace` already resolves on the user's PATH, by any means. */
    pathAlreadyConfigured: boolean;
  }

  interface PathFileReport {
    path: string;
    outcome: 'written' | 'created' | 'unchanged';
  }

  interface PathConfigResult {
    alreadyOnPath: boolean;
    files: PathFileReport[];
    restartRequired: boolean;
  }

  interface DetectedAgents {
    /** Agent ids the skill installer would target — see agent-names.ts. */
    agents: string[];
    /**
     * True when detection could not run at all, as opposed to running and
     * finding nothing. The skill step is still offered in that case (with
     * generic wording) rather than silently vanishing — the install attempt
     * itself then surfaces a real, actionable error.
     */
    detectionFailed: boolean;
  }

  interface LocalIdentity {
    nodeId: string;
    firstName: string;
    lastName: string;
    email: string;
    isBlank: boolean;
  }

  interface IdentityPrefill {
    name: string | null;
    email: string | null;
  }

  interface SkippedAgent {
    agent: string;
    reason: string;
  }

  interface SkillSetupResult {
    success: boolean;
    agentsInstalled: string[];
    agentsSkipped: SkippedAgent[];
    cliOnPath: boolean;
    cliWarning: string | null;
    error: string | null;
    failureIsNew: boolean;
  }

  // ── state ──────────────────────────────────────────────────────────────────

  let currentStep = $state<WizardStep>('path');
  let isLoading = $state(false);
  let stepSuccess = $state(false);
  let stepError = $state<string | null>(null);

  // ── identity step state ──────────────────────────────────────────────────

  // Whether to include the 'identity' step at all — true only while the
  // seeded local person is still blank; a node that already has a name/email
  // (e.g. this wizard re-running after a prior backfill save) is left alone.
  let showIdentity = $state(false);
  let identityFirstName = $state('');
  let identityLastName = $state('');
  let identityEmail = $state('');
  let identityPrefilled = $state(false);
  let identityDone = $state(false);
  // Set when the main wizard's identity step was shown and the user
  // explicitly clicked Skip (never set for identityOnly mode, which has its
  // own dismiss path — see skipIdentity below). Threaded through to
  // `complete_onboarding` so declining here also suppresses the separate
  // backfill nudge on the next launch, instead of re-asking the very next
  // thing the user just said no to.
  let identitySkipped = $state(false);

  // The dialog content element — the focus-trap target and the focus anchor for
  // step transitions (see the $effect below).
  let dialogEl = $state<HTMLElement>();

  // Which steps are active (some may be skipped if prerequisites missing)
  let showSkill = $state(false);

  // Which agents the install will actually target, known BEFORE the install
  // runs — so the question the skill step asks ("Add NodeSpace to ...?") names
  // the same agents the success message afterwards confirms. Empty until
  // detect_agents resolves, and whenever detection failed; the wording falls
  // back to a generic form in that case rather than guessing.
  let detectedAgents = $state<string[]>([]);

  // What was actually configured (for summary)
  let pathDone = $state(false);
  let skillDone = $state(false);

  // The real result of the skill install -- which agents actually got
  // files, and which were detected but had nothing to install. Without
  // this the wizard could only ever say "Claude Code skill" regardless of
  // what actually happened, so a correct multi-agent install (e.g. Claude
  // Code AND Antigravity CLI both installed) read as if only Claude Code was
  // handled at all.
  let skillResult = $state<SkillSetupResult | null>(null);

  // Whether `nodespace` already resolved on the PATH before we ran
  let pathWasAlreadyConfigured = $state(false);

  // The integration flags as saved before this run. Finishing writes them back
  // with what this run did added, so a step skipped because it was already set
  // up does not clear its flag.
  let savedPathConfigured = $state(false);
  let savedSkillConfigured = $state(false);

  // On a re-run, the agents that already have the skill. The skill step says
  // so, and asks only when a detected agent is still without it.
  let skillInstalledAgents = $state<string[]>([]);
  const skillAlreadyConfigured = $derived(
    skillInstalledAgents.length > 0 &&
      detectedAgents.every((agent) => skillInstalledAgents.includes(agent))
  );

  // What configure_path actually did, for the success banner.
  let pathResult = $state<PathConfigResult | null>(null);

  // ── desktop client step state ────────────────────────────────────────────

  // The desktop clients to ask about: installed, not connected, and, except on
  // a re-run, not already declined.
  let desktopOffers = $state<DesktopClientStatus[]>([]);
  // On a re-run, the installed clients that are already connected, which the
  // step reports instead of asking about.
  let desktopConnected = $state<DesktopClientStatus[]>([]);
  let desktopDone = $state(false);

  // Both probes decide which steps follow, so the user cannot move past the
  // PATH or skill step until they have answered: a question that arrived late
  // would otherwise never be asked.
  let agentsProbed = $state(false);
  let desktopProbed = $state(false);
  const probing = $derived(!(agentsProbed && desktopProbed));

  // A probe that never answers would hold setup on its step, so after this long
  // each one stops holding it: the agent probe takes its failure path, and the
  // desktop probe keeps waiting for its answer (below).
  const PROBE_DEADLINE_MS = 15_000;

  function withDeadline<T>(probe: Promise<T>): Promise<T> {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('timed out')), PROBE_DEADLINE_MS);
      probe.then(resolve, reject).finally(() => clearTimeout(timer));
    });
  }

  // The desktop probe has the same deadline, but missing it only stops holding
  // setup: its answer is still taken when it comes. Before the summary that
  // adds the question; on the summary it is too late to ask, so the summary
  // says so and points to Settings.
  let desktopAnswered = $state(false);
  let desktopFoundLate = $state(false);
  const desktopStillChecking = $derived(desktopProbed && !desktopAnswered);

  // The step exists only while there is a client to ask about or report.
  const showDesktop = $derived(desktopOffers.length > 0 || desktopConnected.length > 0);
  const desktopNames = $derived(desktopOffers.map((offer) => offer.displayName).join(' and '));
  const connectedNames = $derived(
    desktopConnected.map((client) => client.displayName).join(' and ')
  );

  // ── derived step sequence ──────────────────────────────────────────────────

  const stepSequence = $derived(
    (() => {
      if (identityOnly) return ['identity'] as WizardStep[];
      const steps: WizardStep[] = [];
      if (showIdentity) steps.push('identity');
      steps.push('path');
      if (showSkill) steps.push('skill');
      // A client found once the summary shows was never asked about, so it
      // gets no step of its own.
      if (showDesktop && !desktopFoundLate) steps.push('desktop');
      steps.push('summary');
      return steps;
    })()
  );

  function nextStep() {
    const seq = stepSequence;
    const idx = seq.indexOf(currentStep);
    if (idx !== -1 && idx < seq.length - 1) {
      currentStep = seq[idx + 1];
      stepSuccess = false;
      stepError = null;
    }
  }

  // ── mount: probe environment ───────────────────────────────────────────────

  onMount(() => {
    let desktopDeadline: ReturnType<typeof setTimeout> | undefined;
    if (identityOnly) {
      currentStep = 'identity';
    } else {
      // `check_onboarding_status` probes the PATH only while setup is
      // incomplete, so a re-run asks for the status that always probes.
      invoke<OnboardingStatus>(rerun ? 'get_integrations_status' : 'check_onboarding_status')
        .then((status) => {
          pathWasAlreadyConfigured = status.pathAlreadyConfigured;
          savedPathConfigured = status.pathConfigured;
          savedSkillConfigured = status.skillConfigured;
          log.debug('Onboarding status loaded', {
            pathAlreadyConfigured: status.pathAlreadyConfigured,
          });
        })
        .catch((err) => {
          log.warn('Could not load onboarding status', err);
        });

      // Separate from the status call above: answering this costs a
      // subprocess, and only the skill step needs it.
      const agentsProbe = withDeadline(invoke<DetectedAgents>('detect_agents'))
        .then((result) => {
          detectedAgents = result.agents;
          // Offer the step when agents were found, and also when detection
          // could not run — the user may well have an agent installed, and a
          // question with generic wording beats silently dropping the step.
          showSkill = detectedAgents.length > 0 || result.detectionFailed;
          log.debug('Agent detection complete', {
            detectedAgents,
            detectionFailed: result.detectionFailed,
            showSkill,
          });
        })
        .catch((err) => {
          // The command itself failing is the same situation as detection
          // failing inside it: offer the step with generic wording.
          showSkill = true;
          log.warn('Could not detect agents', err);
        });
      const skillProbe = rerun
        ? withDeadline(invoke<SkillSetupResult>('get_skill_setup_status'))
            .then((result) => {
              if (result.success) skillInstalledAgents = result.agentsInstalled;
            })
            .catch((err) => {
              // Unknown, so the step asks as it does on a first launch.
              log.warn('Could not read the skill setup status', err);
            })
        : Promise.resolve();
      void Promise.all([agentsProbe, skillProbe]).finally(() => {
        agentsProbed = true;
      });

      desktopDeadline = setTimeout(() => {
        desktopProbed = true;
      }, PROBE_DEADLINE_MS);
      invoke<DesktopClientStatus[]>('get_desktop_clients')
        .then((clients) => {
          // A re-run is a fresh ask: it offers a client the user declined
          // before, and reports one that is already connected.
          const offers = rerun
            ? clients.filter((client) => client.detected && !client.connected)
            : clients.filter((client) => client.offer);
          const connected = rerun
            ? clients.filter((client) => client.detected && client.connected)
            : [];
          desktopFoundLate =
            currentStep === 'summary' && (offers.length > 0 || connected.length > 0);
          desktopOffers = offers;
          desktopConnected = connected;
        })
        .catch((err) => {
          // Nothing found, so nothing is asked. Settings reports the failure
          // and offers a retry.
          log.warn('Could not check for desktop clients', err);
        })
        .finally(() => {
          clearTimeout(desktopDeadline);
          desktopAnswered = true;
          desktopProbed = true;
        });
    }
    loadIdentity();
    return () => clearTimeout(desktopDeadline);
  });

  /**
   * Load the seeded local person's current identity. When it's
   * still blank, include the 'identity' step (asked first, before
   * path/skill) and fetch a best-effort git/OS prefill to show for
   * confirmation — never written until the user explicitly saves.
   */
  async function loadIdentity() {
    try {
      const identity = await invoke<LocalIdentity | null>('get_local_identity');
      if (!identity) {
        log.debug('No local person node to prompt an identity for');
        return;
      }
      if (!identity.isBlank) {
        // Already filled in (e.g. re-opening after a prior save) — nothing to ask.
        return;
      }
      showIdentity = true;
      if (!identityOnly && currentStep === 'path') {
        currentStep = 'identity';
      }
      try {
        const prefill = await invoke<IdentityPrefill>('get_identity_prefill');
        if (prefill.name) {
          const { firstName, lastName } = splitFullName(prefill.name);
          identityFirstName = firstName;
          identityLastName = lastName;
        }
        if (prefill.email) identityEmail = prefill.email;
        identityPrefilled = Boolean(prefill.name || prefill.email);
      } catch (err) {
        log.debug('No identity prefill available', err);
      }
    } catch (err) {
      log.warn('Could not load local identity', err);
    }
  }

  async function handleSaveIdentity() {
    isLoading = true;
    stepError = null;
    try {
      await invoke('set_local_identity', {
        firstName: identityFirstName.trim(),
        lastName: identityLastName.trim(),
        email: identityEmail.trim(),
      });
      identityDone = true;
      log.info('Local identity saved');
      if (identityOnly) {
        await invoke('dismiss_identity_backfill_prompt').catch((err) =>
          log.debug('Could not persist identity-prompt dismissal', err)
        );
        onClose();
        return;
      }
      stepSuccess = true;
    } catch (err) {
      stepError = toError(err).message;
      log.error('Failed to save local identity', err);
    } finally {
      isLoading = false;
    }
  }

  function skipIdentity() {
    log.debug('Skipped identity step');
    if (identityOnly) {
      invoke('dismiss_identity_backfill_prompt').catch((err) =>
        log.debug('Could not persist identity-prompt dismissal', err)
      );
      onClose();
      return;
    }
    identitySkipped = true;
    nextStep();
  }

  // ── step actions ───────────────────────────────────────────────────────────

  async function handleConfigurePath() {
    isLoading = true;
    stepError = null;
    try {
      pathResult = await invoke<PathConfigResult>('configure_path');
      pathDone = true;
      stepSuccess = true;
      log.info('PATH configured successfully');
    } catch (err) {
      stepError = toError(err).message;
      log.error('Failed to configure PATH', err);
    } finally {
      isLoading = false;
    }
  }

  async function handleConfigureSkill() {
    isLoading = true;
    stepError = null;
    try {
      skillResult = await invoke<SkillSetupResult>('configure_skill');
      skillDone = true;
      stepSuccess = true;
      log.info('Skill configured successfully', { agentsInstalled: skillResult.agentsInstalled });
    } catch (err) {
      stepError = toError(err).message;
      log.error('Failed to configure skill', err);
    } finally {
      isLoading = false;
    }
  }

  async function handleConnectDesktop() {
    isLoading = true;
    stepError = null;
    try {
      for (const offer of desktopOffers) {
        await invoke('connect_desktop_client', { client: offer.client });
      }
      desktopDone = true;
      stepSuccess = true;
      log.info('Desktop client connected', { clients: desktopNames });
    } catch (err) {
      stepError = toError(err).message;
      log.error('Failed to connect a desktop client', err);
    } finally {
      isLoading = false;
    }
  }

  // Saved as soon as it is given, so a wizard closed before its last step does
  // not ask again.
  async function declineDesktop() {
    isLoading = true;
    try {
      await invoke('decline_desktop_clients');
    } catch (err) {
      log.warn('Could not remember the answer about desktop clients', err);
    } finally {
      isLoading = false;
    }
    nextStep();
  }

  // The agent list as it appears in the skill step's question. Falls back to
  // "your coding agents" when detection came back empty (a failed or
  // not-yet-resolved probe) — vague, but never wrong, which a guess at one
  // specific agent would not be.
  const detectedAgentsLabel = $derived(
    detectedAgents.length > 0 ? formatAgentList(detectedAgents) : 'your coding agents'
  );

  // Whether Claude Code is among the targets — the plugin-marketplace caveat
  // in the body below is specific to it (no other harness has one), so it is
  // shown only when it can actually apply.
  const claudeCodeTargeted = $derived(detectedAgents.includes('claude-code'));

  function skipCurrentStep() {
    log.debug('Skipped step', { step: currentStep });
    nextStep();
  }

  async function finishWizard() {
    try {
      await invoke('complete_onboarding', {
        pathConfigured: pathDone || savedPathConfigured,
        skillConfigured: skillDone || savedSkillConfigured,
        identitySkipped,
      });
      log.info('Onboarding completed', { pathDone, skillDone, identitySkipped });
    } catch (err) {
      log.warn('Could not persist onboarding completion', err);
    }
    onClose();
  }

  // ── multi-step focus management ────────────────────────────────────────────

  // `focusTrap` moves focus into the dialog on open, traps Tab, and handles
  // Escape — but it does so once, on mount. This wizard swaps its primary action
  // button on every transition (advancing a step, or a configure step
  // succeeding), which unmounts the button that had focus and drops focus to
  // <body>, where the trap's key handler can no longer see Escape/Tab. Re-anchor
  // focus on the new step's primary action after each such transition. Keyed on
  // exactly the state that changes which primary button is shown or enabled, and
  // never moves focus out of a text field.
  $effect(() => {
    // The detection answers change nothing on the identity step, so they must
    // not move focus there.
    const detected =
      currentStep === 'identity' ? '' : `${pathWasAlreadyConfigured}:${probing}`;
    const refocusKey = `${currentStep}:${stepSuccess}:${detected}`;
    if (!dialogEl) return;
    log.debug('Re-anchoring wizard focus', { refocusKey });
    if (dialogEl.querySelector('input:focus')) return;
    // Connecting writes into another program's file, so that question starts on
    // neither answer: a repeated Enter from the previous step must not say yes.
    const asking = currentStep === 'desktop' && !stepSuccess;
    const primary = asking
      ? null
      : dialogEl.querySelector<HTMLElement>('.primary-button:not(:disabled)');
    (primary ?? dialogEl).focus();
  });
</script>

{#if open}
  <div class="onboarding-backdrop" onclick={onClose} role="presentation" tabindex="-1">
    <div
      class="onboarding-dialog"
      bind:this={dialogEl}
      use:coreModal
      use:focusTrap={{ onEscape: onClose }}
      onclick={(e) => e.stopPropagation()}
      onkeydown={(e) => e.stopPropagation()}
      role="dialog"
      aria-modal="true"
      aria-label={rerun ? 'Setup' : 'First-launch setup'}
      tabindex="0"
    >
      <!-- Close button -->
      <button class="close-button" onclick={onClose} aria-label="Close dialog">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" width="18" height="18">
          <line x1="18" y1="6" x2="6" y2="18" />
          <line x1="6" y1="6" x2="18" y2="18" />
        </svg>
      </button>

      <!-- Step indicator (skipped for the single-step backfill nudge) -->
      {#if !identityOnly}
        <div class="step-indicator" aria-hidden="true">
          {#each stepSequence as step (step)}
            <span
              class="step-dot"
              class:active={currentStep === step}
              class:done={stepSequence.indexOf(step) < stepSequence.indexOf(currentStep)}
            ></span>
          {/each}
        </div>
      {/if}

      <!-- ── Identity step ─────────────────────────────────────────────── -->
      {#if currentStep === 'identity'}
        <div class="onboarding-header">
          <h2>Who are you?</h2>
          <p>
            This identifies you as the owner of this database: the person “me” means in
            your views and to the assistant. You can change it any time in
            <strong>Settings → Database</strong>. Skipping leaves it blank — nothing here is
            required.
          </p>
        </div>

        {#if identityPrefilled && !identityDone}
          <div class="info-banner">
            Suggested from your git/OS account. Review and edit below — nothing is saved until
            you click Save.
          </div>
        {/if}

        {#if identityDone && !identityOnly}
          <div class="success-banner">Saved. You're recorded as the owner of this database.</div>
          <div class="step-actions">
            <button class="primary-button" onclick={nextStep}>Next</button>
          </div>
        {:else}
          {#if stepError}
            <div class="error-banner">{stepError}</div>
          {/if}
          <div class="field">
            <label for="identity-first-name">First name</label>
            <input
              id="identity-first-name"
              type="text"
              class="text-input"
              bind:value={identityFirstName}
              placeholder="First name"
              disabled={isLoading}
            />
          </div>
          <div class="field">
            <label for="identity-last-name">Last name</label>
            <input
              id="identity-last-name"
              type="text"
              class="text-input"
              bind:value={identityLastName}
              placeholder="Last name"
              disabled={isLoading}
            />
          </div>
          <div class="field">
            <label for="identity-email">Email</label>
            <input
              id="identity-email"
              type="email"
              class="text-input"
              bind:value={identityEmail}
              placeholder="you@example.com"
              disabled={isLoading}
            />
          </div>
          <div class="step-actions">
            <button class="primary-button" onclick={handleSaveIdentity} disabled={isLoading}>
              {isLoading ? 'Saving…' : 'Save'}
            </button>
            <button class="skip-button" onclick={skipIdentity} disabled={isLoading}>Skip</button>
          </div>
        {/if}
      {/if}

      <!-- ── PATH step ──────────────────────────────────────────────────── -->
      {#if currentStep === 'path'}
        <div class="onboarding-header">
          <h2>Add NodeSpace to your terminal?</h2>
          <p>
            Adds <code>~/.nodespace/bin</code> to your <code>PATH</code> so you can run
            <code>nodespace</code> from any terminal.
          </p>
        </div>

        {#if pathWasAlreadyConfigured}
          <div class="info-banner">
            Already configured — <code>nodespace</code> already runs from your terminal.
          </div>
          <div class="step-actions">
            <button class="primary-button" onclick={nextStep} disabled={probing}>Next</button>
          </div>
        {:else if stepSuccess}
          <div class="success-banner">
            {#each pathResult?.files ?? [] as file (file.path)}
              <div>
                {#if file.outcome === 'created'}Created{:else if file.outcome === 'written'}Added to{:else}Already in{/if}
                <code>{file.path}</code>.
              </div>
            {/each}
            {#if pathResult?.restartRequired}
              <div>
                Restart open terminals and agent sessions — only new ones see the change.
              </div>
            {/if}
          </div>
          <div class="step-actions">
            <button class="primary-button" onclick={nextStep} disabled={probing}>Next</button>
          </div>
        {:else}
          {#if stepError}
            <div class="error-banner">{stepError}</div>
          {/if}
          <div class="step-actions">
            <button class="primary-button" onclick={handleConfigurePath} disabled={isLoading}>
              {isLoading ? 'Configuring…' : 'Add to PATH'}
            </button>
            <button class="skip-button" onclick={skipCurrentStep} disabled={isLoading || probing}>
              Skip
            </button>
          </div>
        {/if}
      {/if}

      <!-- ── Skill step ─────────────────────────────────────────────────── -->
      {#if currentStep === 'skill'}
        <div class="onboarding-header">
          <h2>Add NodeSpace to {detectedAgentsLabel}?</h2>
          <p>
            Installs a <code>SKILL.md</code> file into each agent's skills directory so
            {detectedAgentsLabel} know{detectedAgents.length === 1 ? 's' : ''} how to interact with
            your knowledge graph. Claude Code, Pi and OpenCode also get a NodeSpace plugin. Codex
            and Antigravity get NodeSpace hooks and one marked block added to your own instructions
            file for that agent; nothing else in that file is changed. This copy updates each time NodeSpace itself
            updates.
            {#if claudeCodeTargeted}
              If you already have the skill in Claude Code via
              <code>/plugin install nodespace@...</code>, that copy stays in charge — it tracks its
              own marketplace updates, and this step won't overwrite it.
            {/if}
          </p>
        </div>

        {#if skillAlreadyConfigured && !stepSuccess}
          <div class="info-banner">
            Already configured — the skill is installed into {formatAgentList(
              skillInstalledAgents
            )}.
          </div>
          <div class="step-actions">
            <button class="primary-button" onclick={nextStep} disabled={probing}>Next</button>
          </div>
        {:else if stepSuccess}
          <div class="success-banner">
            {#if skillResult && skillResult.agentsInstalled.length > 0}
              Skill installed into: {formatAgentList(skillResult.agentsInstalled)}. Picked up
              automatically on each agent's next session.
            {:else if skillResult && skillResult.agentsSkipped.length > 0}
              Nothing new to install — see below.
            {:else}
              Agent integration is set up.
            {/if}
          </div>
          {#if skillResult && skillResult.agentsSkipped.length > 0}
            <div class="info-banner">
              {#each skillResult.agentsSkipped as skipped (skipped.agent)}
                {displayAgentName(skipped.agent)}: {skipped.reason}<br />
              {/each}
            </div>
          {/if}
          <div class="step-actions">
            <button class="primary-button" onclick={nextStep} disabled={probing}>Next</button>
          </div>
        {:else}
          {#if skillInstalledAgents.length > 0}
            <div class="info-banner">
              Already installed into {formatAgentList(skillInstalledAgents)}.
            </div>
          {/if}
          {#if stepError}
            <div class="error-banner">{stepError}</div>
          {/if}
          <div class="step-actions">
            <button class="primary-button" onclick={handleConfigureSkill} disabled={isLoading}>
              {isLoading ? 'Installing…' : 'Add Skill'}
            </button>
            <button class="skip-button" onclick={skipCurrentStep} disabled={isLoading || probing}>
              Skip
            </button>
          </div>
        {/if}
      {/if}

      <!-- ── Desktop client step ───────────────────────────────────────── -->
      {#if currentStep === 'desktop' && desktopOffers.length === 0}
        <div class="onboarding-header">
          <h2>Connect your desktop chat apps?</h2>
          <p>
            A desktop chat has no terminal, so it reaches NodeSpace through an entry in its own
            configuration file.
          </p>
        </div>
        <div class="info-banner">Already configured — {connectedNames} is connected.</div>
        <div class="step-actions">
          <button class="primary-button" onclick={nextStep}>Next</button>
        </div>
      {:else if currentStep === 'desktop'}
        <div class="onboarding-header">
          <h2>Connect {desktopNames} to NodeSpace?</h2>
          <p>
            A desktop chat has no terminal, so it reaches NodeSpace through an entry in its own
            configuration file. Connecting adds a <code>nodespace</code> entry and keeps the rest
            of the file. The chat can then run NodeSpace commands against whichever database is
            active.
          </p>
        </div>

        {#if desktopConnected.length > 0}
          <div class="info-banner">Already connected: {connectedNames}.</div>
        {/if}

        <ul class="file-list">
          {#each desktopOffers as offer (offer.client)}
            <li>{offer.displayName}: <code>{offer.configPath}</code></li>
          {/each}
        </ul>

        {#if stepSuccess}
          <div class="success-banner">Connected. Quit and reopen {desktopNames} to use it.</div>
          <div class="step-actions">
            <button class="primary-button" onclick={nextStep}>Next</button>
          </div>
        {:else}
          {#if stepError}
            <div class="error-banner">{stepError}</div>
          {/if}
          <div class="step-actions">
            <button class="primary-button" onclick={handleConnectDesktop} disabled={isLoading}>
              {isLoading ? 'Working…' : 'Connect'}
            </button>
            <button class="skip-button" onclick={declineDesktop} disabled={isLoading}>
              Don't connect
            </button>
          </div>
        {/if}
      {/if}

      <!-- ── Summary step ───────────────────────────────────────────────── -->
      {#if currentStep === 'summary'}
        <div class="onboarding-header">
          <h2>You're all set!</h2>
          <p>Here's a summary of what was configured.</p>
        </div>

        <!-- Polite: a late desktop probe can change this list once it shows. -->
        <ul class="summary-list" aria-live="polite">
          {#if showIdentity}
            <li class:configured={identityDone} class:skipped={!identityDone}>
              <span class="summary-icon">
                {#if identityDone}
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                    <polyline points="20 6 9 17 4 12" />
                  </svg>
                {:else}
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                    <line x1="18" y1="6" x2="6" y2="18" />
                    <line x1="6" y1="6" x2="18" y2="18" />
                  </svg>
                {/if}
              </span>
              <span>
                Your identity
                {#if !identityDone}<span class="summary-note">(skipped)</span>{/if}
              </span>
            </li>
          {/if}

          <li class:configured={pathDone || pathWasAlreadyConfigured} class:skipped={!pathDone && !pathWasAlreadyConfigured}>
            <span class="summary-icon">
              {#if pathDone || pathWasAlreadyConfigured}
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                  <polyline points="20 6 9 17 4 12" />
                </svg>
              {:else}
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                  <line x1="18" y1="6" x2="6" y2="18" />
                  <line x1="6" y1="6" x2="18" y2="18" />
                </svg>
              {/if}
            </span>
            <span>
              Terminal PATH
              {#if pathWasAlreadyConfigured && !pathDone}
                <span class="summary-note">(already configured)</span>
              {:else if !pathDone}
                <span class="summary-note">(skipped)</span>
              {/if}
            </span>
          </li>

          {#if showSkill}
            <li
              class:configured={skillDone || skillAlreadyConfigured}
              class:skipped={!skillDone && !skillAlreadyConfigured}
            >
              <span class="summary-icon">
                {#if skillDone || skillAlreadyConfigured}
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                    <polyline points="20 6 9 17 4 12" />
                  </svg>
                {:else}
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                    <line x1="18" y1="6" x2="6" y2="18" />
                    <line x1="6" y1="6" x2="18" y2="18" />
                  </svg>
                {/if}
              </span>
              <span>
                {#if skillDone && skillResult && skillResult.agentsInstalled.length > 0}
                  NodeSpace skill — {formatAgentList(skillResult.agentsInstalled)}
                {:else}
                  NodeSpace skill
                {/if}
                {#if !skillDone && skillAlreadyConfigured}
                  <span class="summary-note">(already configured)</span>
                {:else if !skillDone}<span class="summary-note">(skipped)</span>{/if}
              </span>
            </li>
          {/if}

          {#if desktopConnected.length > 0}
            <li class="configured">
              <span class="summary-icon">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                  <polyline points="20 6 9 17 4 12" />
                </svg>
              </span>
              <span>
                {connectedNames}
                <span class="summary-note">(already connected)</span>
              </span>
            </li>
          {/if}
          {#if desktopOffers.length > 0}
            <li class:configured={desktopDone} class:skipped={!desktopDone}>
              <span class="summary-icon">
                {#if desktopDone}
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                    <polyline points="20 6 9 17 4 12" />
                  </svg>
                {:else}
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                    <line x1="18" y1="6" x2="6" y2="18" />
                    <line x1="6" y1="6" x2="18" y2="18" />
                  </svg>
                {/if}
              </span>
              <span>
                {desktopNames}
                {#if desktopFoundLate}
                  <span class="summary-note">
                    (found after setup moved on — connect it in Settings &rarr; Integrations)
                  </span>
                {:else if !desktopDone}<span class="summary-note">(not connected)</span>{/if}
              </span>
            </li>
          {:else if !showDesktop && desktopStillChecking}
            <li class="skipped">
              <span class="summary-icon">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" width="14" height="14">
                  <line x1="6" y1="12" x2="18" y2="12" />
                </svg>
              </span>
              <span>
                Desktop chat apps
                <span class="summary-note">
                  (still checking — connect one in Settings &rarr; Integrations)
                </span>
              </span>
            </li>
          {/if}
        </ul>

        <p class="settings-hint">
          You can revisit these integrations at any time in
          <strong>Settings &rarr; Integrations</strong>.
        </p>

        <div class="step-actions">
          <button class="primary-button" onclick={finishWizard}>Open NodeSpace</button>
        </div>
      {/if}
    </div>
  </div>
{/if}

<style>
  .onboarding-backdrop {
    position: fixed;
    /* An open modal dialog (bits-ui) sets pointer-events: none on <body>;
       without this the overlay inherits it and takes no click. */
    pointer-events: auto;
    inset: 0;
    background: hsl(0 0% 0% / 0.5);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 200;
    padding: 1rem;
  }

  .onboarding-dialog {
    background: hsl(var(--background));
    border: 1px solid hsl(var(--border));
    border-radius: 0.75rem;
    padding: 2rem;
    max-width: 30rem;
    width: 100%;
    position: relative;
    max-height: 85vh;
    overflow-y: auto;
    box-shadow: 0 12px 40px hsl(0 0% 0% / 0.15);
  }

  .close-button {
    position: absolute;
    top: 0.75rem;
    right: 0.75rem;
    background: none;
    border: none;
    cursor: pointer;
    color: hsl(var(--muted-foreground));
    padding: 0.25rem;
    border-radius: 0.25rem;
    display: flex;
    align-items: center;
  }

  .close-button:hover {
    color: hsl(var(--foreground));
  }

  /* Step dots */
  .step-indicator {
    display: flex;
    gap: 0.375rem;
    margin-bottom: 1.5rem;
  }

  .step-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: hsl(var(--muted-foreground) / 0.3);
  }

  .step-dot.active {
    background: hsl(var(--primary));
    width: 18px;
    border-radius: 3px;
  }

  .step-dot.done {
    background: hsl(var(--primary) / 0.5);
  }

  /* Header */
  .onboarding-header {
    margin-bottom: 1.5rem;
  }

  .onboarding-header h2 {
    font-size: 1.25rem;
    font-weight: 600;
    margin: 0 0 0.375rem;
    color: hsl(var(--foreground));
  }

  .onboarding-header p {
    font-size: 0.875rem;
    color: hsl(var(--muted-foreground));
    margin: 0;
    line-height: 1.5;
  }

  .onboarding-header code {
    font-size: 0.8125rem;
    background: hsl(var(--muted));
    padding: 0.1em 0.3em;
    border-radius: 3px;
    color: hsl(var(--foreground));
  }

  /* Banners */
  .success-banner {
    font-size: 0.875rem;
    color: hsl(var(--success));
    background: hsl(var(--success) / 0.1);
    border: 1px solid hsl(var(--success) / 0.25);
    border-radius: 0.375rem;
    padding: 0.625rem 0.875rem;
    margin-bottom: 1.25rem;
    line-height: 1.5;
  }

  .success-banner code {
    font-size: 0.8125rem;
    background: hsl(142 76% 36% / 0.12);
    padding: 0.1em 0.3em;
    border-radius: 3px;
  }

  .info-banner {
    font-size: 0.875rem;
    color: hsl(var(--muted-foreground));
    background: hsl(var(--muted) / 0.5);
    border: 1px solid hsl(var(--border));
    border-radius: 0.375rem;
    padding: 0.625rem 0.875rem;
    margin-bottom: 1.25rem;
    line-height: 1.5;
  }

  .error-banner {
    font-size: 0.875rem;
    /* The state color itself, not --destructive-foreground: that token is the
       text color for a SOLID fill, and on a tint it renders near-invisible —
       1.18:1 in light, 1.26:1 in dark. Against the tint, --destructive is
       4.55:1 light / 5.52:1 dark. */
    color: hsl(var(--destructive));
    background: hsl(var(--destructive) / 0.1);
    border: 1px solid hsl(var(--destructive) / 0.3);
    border-radius: 0.375rem;
    padding: 0.625rem 0.875rem;
    margin-bottom: 1.25rem;
    line-height: 1.5;
  }

  /* The files the desktop client step would change */
  .file-list {
    list-style: none;
    margin: 0 0 1.25rem;
    padding: 0;
    font-size: 0.875rem;
    color: hsl(var(--foreground));
    line-height: 1.5;
  }

  .file-list code {
    font-size: 0.8125rem;
    background: hsl(var(--muted));
    padding: 0.1em 0.3em;
    border-radius: 3px;
    overflow-wrap: anywhere;
  }

  /* Actions */
  /* Identity step fields */
  .field {
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
    margin-bottom: 0.875rem;
  }

  .field label {
    font-size: 0.75rem;
    color: hsl(var(--muted-foreground));
    font-weight: 500;
  }

  .text-input {
    font-size: 0.875rem;
    padding: 0.5rem 0.625rem;
    border-radius: 0.375rem;
    border: 1px solid hsl(var(--border));
    background: hsl(var(--background));
    color: hsl(var(--foreground));
  }

  .text-input:disabled {
    opacity: 0.6;
  }

  .step-actions {
    display: flex;
    align-items: center;
    gap: 0.75rem;
  }

  .primary-button {
    padding: 0.5rem 1.25rem;
    border-radius: 0.375rem;
    border: none;
    background: hsl(var(--primary));
    color: hsl(var(--primary-foreground));
    font-size: 0.875rem;
    font-weight: 500;
    cursor: pointer;
  }

  .primary-button:hover:not(:disabled) {
    background: hsl(var(--primary-hover));
  }

  .primary-button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .skip-button {
    background: none;
    border: none;
    cursor: pointer;
    font-size: 0.875rem;
    color: hsl(var(--muted-foreground));
    padding: 0.5rem 0.25rem;
  }

  .skip-button:hover:not(:disabled) {
    color: hsl(var(--foreground));
  }

  .skip-button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  /* Summary */
  .summary-list {
    list-style: none;
    margin: 0 0 1.25rem;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 0.625rem;
  }

  .summary-list li {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    font-size: 0.875rem;
    color: hsl(var(--muted-foreground));
  }

  .summary-list li.configured {
    color: hsl(var(--foreground));
  }

  .summary-icon {
    display: flex;
    align-items: center;
    flex-shrink: 0;
  }

  .summary-list li.configured .summary-icon {
    color: hsl(142 76% 36%);
  }

  .summary-list li.skipped .summary-icon {
    color: hsl(var(--muted-foreground) / 0.5);
  }

  .summary-note {
    font-size: 0.8125rem;
    color: hsl(var(--muted-foreground));
    margin-left: 0.25rem;
  }

  .settings-hint {
    font-size: 0.8125rem;
    color: hsl(var(--muted-foreground));
    margin: 0 0 1.5rem;
    line-height: 1.5;
  }
</style>
