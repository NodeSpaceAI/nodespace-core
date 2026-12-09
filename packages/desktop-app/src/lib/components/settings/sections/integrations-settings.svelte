<script lang="ts">
  import { onMount } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { createLogger } from '$lib/utils/logger';
  import { toError } from '$lib/types/errors';
  import { Button } from '$lib/components/ui/button';
  import { Badge } from '$lib/components/ui/badge';
  import { Card, CardHeader, CardContent } from '$lib/components/ui/card';
  import { cn } from '$lib/utils';
  import { formatAgentList } from '$lib/utils/agent-names';
  import type { DesktopClientStatus } from '$lib/types/desktop-client';
  import { setupWizardStore } from '$lib/stores/setup-wizard.svelte';

  const log = createLogger('IntegrationsSettings');

  interface IntegrationStatus {
    /** `nodespace` resolves on the user's PATH, by any means. */
    pathAlreadyConfigured: boolean;
    /** A shell rc file carries NodeSpace's own PATH line. */
    pathExportPresent: boolean;
  }

  interface PathConfigResult {
    alreadyOnPath: boolean;
    files: { path: string; outcome: 'written' | 'created' | 'unchanged' }[];
    restartRequired: boolean;
  }

  interface DetectedAgents {
    /** Agent ids the skill installer would target — see agent-names.ts. */
    agents: string[];
    /** True when detection could not run at all (vs. finding nothing). */
    detectionFailed: boolean;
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
  }

  let status = $state<IntegrationStatus | null>(null);
  // Fetched once on mount, separately from `status`: answering it costs a
  // subprocess, and nothing on this panel changes which agents exist on the
  // machine (installing the skill INTO an agent does not create one).
  let detected = $state<DetectedAgents | null>(null);
  let skillResult = $state<SkillSetupResult | null>(null);

  let pathWorking = $state(false);
  let skillWorking = $state(false);
  let pathFeedback = $state<{ ok: boolean; message: string } | null>(null);
  let skillFeedback = $state<{ ok: boolean; message: string } | null>(null);

  // True once a load attempt has settled with at least one failed command.
  let loadFailed = $state(false);

  // The three commands are independent: one failing must not hide the others.
  async function loadStatus() {
    loadFailed = false;
    const [statusResult, skillStatusResult, detectResult] = await Promise.allSettled([
      invoke<IntegrationStatus>('get_integrations_status'),
      invoke<SkillSetupResult>('get_skill_setup_status'),
      invoke<DetectedAgents>('detect_agents')
    ]);
    if (statusResult.status === 'fulfilled') status = statusResult.value;
    if (skillStatusResult.status === 'fulfilled') skillResult = skillStatusResult.value;
    if (detectResult.status === 'fulfilled') detected = detectResult.value;
    for (const result of [statusResult, skillStatusResult, detectResult]) {
      if (result.status === 'rejected') {
        loadFailed = true;
        log.warn('Could not load integration status', result.reason);
      }
    }
  }

  onMount(() => {
    void loadStatus();
    void loadDesktopClients();
  });

  // The wizard can change every card here, so they are read again once it
  // closes.
  function runSetupAgain() {
    setupWizardStore.show('rerun', () => {
      void loadStatus();
      void loadDesktopClients();
    });
  }

  // ── DESKTOP CLIENTS ───────────────────────────────────────────────────────

  let desktopClients = $state<DesktopClientStatus[] | null>(null);
  let desktopLoadFailed = $state(false);
  // The client whose connection is being changed, and whether it is being
  // connected or disconnected.
  let desktopWorking = $state<{ client: string; connect: boolean } | null>(null);
  // The outcome of the last connect or disconnect. Shown outside the client's
  // card, which the re-read after a change takes away when that read fails.
  let desktopFeedback = $state<{ ok: boolean; message: string } | null>(null);

  async function loadDesktopClients() {
    desktopLoadFailed = false;
    try {
      desktopClients = await invoke<DesktopClientStatus[]>('get_desktop_clients');
    } catch (err) {
      // A state read before a change may no longer be true, so show none.
      desktopClients = null;
      desktopLoadFailed = true;
      log.warn('Could not check for desktop clients', err);
    }
  }

  async function changeDesktopConnection(client: DesktopClientStatus, connect: boolean) {
    desktopWorking = { client: client.client, connect };
    desktopFeedback = null;
    try {
      await invoke(connect ? 'connect_desktop_client' : 'disconnect_desktop_client', {
        client: client.client
      });
      const done = connect ? 'Connected' : 'Disconnected';
      desktopFeedback = {
        ok: true,
        message: `${client.displayName}: ${done}. Quit and reopen it to apply the change.`
      };
    } catch (err) {
      desktopFeedback = { ok: false, message: `${client.displayName}: ${toError(err).message}` };
    } finally {
      await loadDesktopClients();
      desktopWorking = null;
    }
  }

  // ── PATH ──────────────────────────────────────────────────────────────────

  async function addToPath() {
    pathWorking = true;
    pathFeedback = null;
    try {
      const result = await invoke<PathConfigResult>('configure_path');
      status = await invoke<IntegrationStatus>('get_integrations_status');
      const files = result.files.map((f) => `${f.path} (${f.outcome})`).join(', ');
      const restart = result.restartRequired
        ? ' Restart open terminals and agent sessions to pick it up.'
        : '';
      pathFeedback = {
        ok: true,
        message: result.alreadyOnPath
          ? 'nodespace already runs from your terminal; nothing was changed.'
          : `~/.nodespace/bin added to PATH: ${files}.${restart}`
      };
    } catch (err) {
      pathFeedback = { ok: false, message: toError(err).message };
    } finally {
      pathWorking = false;
    }
  }

  async function removeFromPath() {
    pathWorking = true;
    pathFeedback = null;
    try {
      await invoke('remove_from_path');
      status = await invoke<IntegrationStatus>('get_integrations_status');
      pathFeedback = { ok: true, message: '~/.nodespace/bin removed from PATH in your shell profiles.' };
    } catch (err) {
      pathFeedback = { ok: false, message: toError(err).message };
    } finally {
      pathWorking = false;
    }
  }

  // ── SKILL ─────────────────────────────────────────────────────────────────

  async function addSkill() {
    skillWorking = true;
    skillFeedback = null;
    try {
      const result = await invoke<SkillSetupResult>('install_skill', { force: true });
      skillResult = result;
      status = await invoke<IntegrationStatus>('get_integrations_status');
      if (result.success) {
        const installed = result.agentsInstalled.length > 0
          ? `Installed into: ${formatAgentList(result.agentsInstalled)}.`
          : 'Already up to date — no changes needed.';
        const skipped = result.agentsSkipped.length > 0
          ? ` ${result.agentsSkipped.map((s) => `${s.agent}: ${s.reason}`).join('; ')}.`
          : '';
        skillFeedback = { ok: true, message: installed + skipped };
      } else {
        skillFeedback = { ok: false, message: result.error ?? 'Skill installation failed.' };
      }
    } catch (err) {
      skillFeedback = { ok: false, message: toError(err).message };
    } finally {
      skillWorking = false;
    }
  }

  async function removeSkill() {
    skillWorking = true;
    skillFeedback = null;
    try {
      await invoke('remove_skill');
      skillResult = await invoke<SkillSetupResult>('get_skill_setup_status');
      status = await invoke<IntegrationStatus>('get_integrations_status');
      skillFeedback = { ok: true, message: 'NodeSpace skill removed from every agent it was installed into.' };
    } catch (err) {
      skillFeedback = { ok: false, message: toError(err).message };
    } finally {
      skillWorking = false;
    }
  }

  // Our own rc line counts too: this process's PATH probe cannot see a line
  // written a moment ago until a new shell exists.
  const pathIsConfigured = $derived(
    (status?.pathAlreadyConfigured ?? false) || (status?.pathExportPresent ?? false)
  );
  const skillIsInstalled = $derived(skillResult?.success ?? false);
  const detectedAgents = $derived(detected?.agents ?? []);
  // A detection failure must not present as "no agents installed" — the
  // controls stay enabled so the install attempt can surface a real error.
  const anyAgentDetected = $derived(detectedAgents.length > 0 || detected?.detectionFailed === true);
  // "No agent" is only a fact once detection actually answered.
  // A failed load leaves at least one of the two answers missing; Retry re-runs it.
  const needsRetry = $derived(loadFailed && (status === null || detected === null));
  const noAgentsInstalled = $derived(detected !== null && !anyAgentDetected);
  const detectedAgentsLabel = $derived(
    detectedAgents.length > 0 ? formatAgentList(detectedAgents) : 'your coding agents'
  );
</script>

<div class="max-w-[640px]">
  <h2 class="text-foreground mb-1.5 text-xl font-semibold">Integrations</h2>
  <p class="text-muted-foreground mb-6 text-sm leading-relaxed">
    Manage how NodeSpace integrates with your shell and AI agents.
  </p>

  <!-- Setup wizard, run again -->
  <Card class="mb-4 gap-0 rounded-lg py-0">
    <CardHeader class="p-5 pb-4">
      <div class="mb-1.5 flex items-center gap-2.5">
        <span class="text-foreground text-[0.9375rem] font-semibold">Setup</span>
      </div>
      <p class="text-muted-foreground m-0 text-sm leading-relaxed">
        Walks through setup again and asks about everything this machine can use, including
        anything added since you first set up NodeSpace or declined then.
      </p>
    </CardHeader>
    <CardContent class="px-5 pb-5">
      <Button variant="outline" size="sm" onclick={runSetupAgain}>Run setup again</Button>
    </CardContent>
  </Card>

  <!-- CLI PATH -->
  <Card class="mb-4 gap-0 rounded-lg py-0">
    <CardHeader class="p-5 pb-4">
      <div class="mb-1.5 flex items-center gap-2.5">
        <span class="text-foreground text-[0.9375rem] font-semibold">CLI PATH</span>
        {#if status === null && loadFailed}
          <Badge variant="secondary">Status unavailable</Badge>
        {:else if status === null}
          <Badge variant="secondary">Checking…</Badge>
        {:else if pathIsConfigured}
          <Badge class="border-green-500/25 bg-green-500/10 text-green-700">Configured</Badge>
        {:else}
          <Badge class="border-amber-500/25 bg-amber-500/10 text-amber-700">Not configured</Badge>
        {/if}
      </div>
      <p class="text-muted-foreground m-0 text-sm leading-relaxed">
        Adds <code class="bg-muted text-foreground rounded px-1 py-0.5 text-[0.8125rem]">~/.nodespace/bin</code> to your PATH so you can run
        <code class="bg-muted text-foreground rounded px-1 py-0.5 text-[0.8125rem]">nodespace</code> from any terminal session.
      </p>
    </CardHeader>
    <CardContent class="px-5 pb-5">
      {#if pathFeedback !== null}
        <div class={pathFeedback.ok
          ? 'mb-4 rounded-md border border-green-500/25 bg-green-500/10 px-3.5 py-2.5 text-sm leading-relaxed text-green-700'
          : 'border-destructive/30 bg-destructive/10 text-destructive mb-4 rounded-md border px-3.5 py-2.5 text-sm leading-relaxed'
        }>
          {pathFeedback.message}
        </div>
      {/if}
      <div class="flex gap-3">
        {#if status?.pathExportPresent}
          <Button variant="outline" size="sm" onclick={removeFromPath} disabled={pathWorking}>
            {pathWorking ? 'Removing…' : 'Remove from PATH'}
          </Button>
        {:else if status === null}
          {#if loadFailed}
            <Button variant="outline" size="sm" onclick={loadStatus}>Retry</Button>
          {:else}
            <Button size="sm" disabled>Add to PATH</Button>
          {/if}
        {:else if pathIsConfigured}
          <!-- Resolved by something else (e.g. the Homebrew cask): nothing of ours to add or remove. -->
        {:else}
          <Button size="sm" onclick={addToPath} disabled={pathWorking}>
            {pathWorking ? 'Adding…' : 'Add to PATH'}
          </Button>
        {/if}
      </div>
    </CardContent>
  </Card>

  <!-- Agent Skill -->
  <Card class={cn('mb-4 gap-0 rounded-lg py-0', noAgentsInstalled && 'opacity-60')}>
    <CardHeader class="p-5 pb-4">
      <div class="mb-1.5 flex items-center gap-2.5">
        <span class="text-foreground text-[0.9375rem] font-semibold">Agent Skill</span>
        {#if loadFailed && detected === null}
          <Badge variant="secondary">Could not check agents</Badge>
        {:else if loadFailed && status === null}
          <Badge variant="secondary">Status unavailable</Badge>
        {:else if status === null || detected === null}
          <Badge variant="secondary">Checking…</Badge>
        {:else if noAgentsInstalled}
          <Badge variant="secondary">No agents detected</Badge>
        {:else if skillIsInstalled}
          <Badge class="border-green-500/25 bg-green-500/10 text-green-700">Installed</Badge>
        {:else}
          <Badge class="border-amber-500/25 bg-amber-500/10 text-amber-700">Not installed</Badge>
        {/if}
      </div>
      <p class="text-muted-foreground m-0 text-sm leading-relaxed">
        {#if detected === null && loadFailed}
          NodeSpace could not check which coding agents are installed.
        {:else if noAgentsInstalled}
          No supported coding agent is installed. Install one to enable NodeSpace tools in its CLI
          sessions.
        {:else}
          NodeSpace tools available in {detectedAgentsLabel} sessions via a
          <code class="bg-muted text-foreground rounded px-1 py-0.5 text-[0.8125rem]">SKILL.md</code>
          in each agent's skills directory, with a NodeSpace plugin or hooks where the agent loads
          them, and one marked block in your instructions file for Codex and Antigravity.
        {/if}
      </p>
    </CardHeader>
    <CardContent class="px-5 pb-5">
      {#if !noAgentsInstalled && skillResult?.cliWarning}
        <div class="mb-4 flex items-start gap-2 rounded-md border border-amber-500/20 bg-amber-500/10 px-3.5 py-2.5 text-sm leading-relaxed text-amber-700">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" width="15" height="15" class="mt-0.5 shrink-0" aria-hidden="true">
            <path d="M10.29 3.86L1.82 18a2 2 0 001.71 3h16.94a2 2 0 001.71-3L13.71 3.86a2 2 0 00-3.42 0z" />
            <line x1="12" y1="9" x2="12" y2="13" />
            <line x1="12" y1="17" x2="12.01" y2="17" />
          </svg>
          <span>{skillResult.cliWarning}</span>
        </div>
      {/if}

      {#if skillFeedback !== null}
        <div class={skillFeedback.ok
          ? 'mb-4 rounded-md border border-green-500/25 bg-green-500/10 px-3.5 py-2.5 text-sm leading-relaxed text-green-700'
          : 'border-destructive/30 bg-destructive/10 text-destructive mb-4 rounded-md border px-3.5 py-2.5 text-sm leading-relaxed'
        }>
          {skillFeedback.message}
        </div>
      {/if}

      <div class="flex gap-3">
        {#if needsRetry}
          <Button variant="outline" size="sm" onclick={loadStatus}>Retry</Button>
        {:else if detected === null || noAgentsInstalled}
          <Button size="sm" disabled>Add Skill</Button>
        {:else if skillIsInstalled}
          <Button size="sm" onclick={addSkill} disabled={skillWorking}>
            {skillWorking ? 'Reinstalling…' : 'Reinstall Skill'}
          </Button>
          <Button variant="outline" size="sm" onclick={removeSkill} disabled={skillWorking}>
            {skillWorking ? 'Removing…' : 'Remove Skill'}
          </Button>
        {:else}
          <Button size="sm" onclick={addSkill} disabled={skillWorking}>
            {skillWorking ? 'Installing…' : 'Add Skill'}
          </Button>
        {/if}
      </div>
    </CardContent>
  </Card>

  <!-- Desktop chat clients -->
  {#if desktopFeedback}
    <div
      role="status"
      class={desktopFeedback.ok
        ? 'mb-4 rounded-md border border-green-500/25 bg-green-500/10 px-3.5 py-2.5 text-sm leading-relaxed text-green-700'
        : 'border-destructive/30 bg-destructive/10 text-destructive mb-4 rounded-md border px-3.5 py-2.5 text-sm leading-relaxed'
      }
    >
      {desktopFeedback.message}
    </div>
  {/if}
  {#if desktopClients === null}
    <Card class="mb-4 gap-0 rounded-lg py-0">
      <CardHeader class="p-5">
        <div class="flex items-center gap-2.5">
          <span class="text-foreground text-[0.9375rem] font-semibold">Desktop Chat</span>
          <Badge variant="secondary">
            {desktopLoadFailed ? 'Could not check desktop apps' : 'Checking…'}
          </Badge>
        </div>
        {#if desktopLoadFailed}
          <div class="mt-3">
            <Button variant="outline" size="sm" onclick={loadDesktopClients}>Check again</Button>
          </div>
        {/if}
      </CardHeader>
    </Card>
  {:else}
    {#each desktopClients as client (client.client)}
      <Card class={cn('mb-4 gap-0 rounded-lg py-0', !client.detected && !client.connected && 'opacity-60')}>
        <CardHeader class="p-5 pb-4">
          <div class="mb-1.5 flex items-center gap-2.5">
            <span class="text-foreground text-[0.9375rem] font-semibold">{client.displayName}</span>
            {#if client.problem}
              <Badge class="border-amber-500/25 bg-amber-500/10 text-amber-700">Config unreadable</Badge>
            {:else if client.connected && client.foreignCommand}
              <Badge class="border-amber-500/25 bg-amber-500/10 text-amber-700">Connected to another command</Badge>
            {:else if client.connected}
              <Badge class="border-green-500/25 bg-green-500/10 text-green-700">Connected</Badge>
            {:else if !client.detected}
              <Badge variant="secondary">Not found</Badge>
            {:else}
              <Badge class="border-amber-500/25 bg-amber-500/10 text-amber-700">Not connected</Badge>
            {/if}
          </div>
          <p class="text-muted-foreground m-0 text-sm leading-relaxed">
            Lets a {client.displayName} chat run NodeSpace commands against the active database,
            through a <code class="bg-muted text-foreground rounded px-1 py-0.5 text-[0.8125rem]">nodespace</code>
            entry in
            <code class="bg-muted text-foreground rounded px-1 py-0.5 text-[0.8125rem] [overflow-wrap:anywhere]">{client.configPath}</code>.
          </p>
        </CardHeader>
        <CardContent class="px-5 pb-5">
          {#if client.problem}
            <div class="mb-4 rounded-md border border-amber-500/20 bg-amber-500/10 px-3.5 py-2.5 text-sm leading-relaxed text-amber-700">
              {client.problem}
            </div>
          {/if}
          {#if client.connected && client.foreignCommand}
            <div class="mb-4 rounded-md border border-amber-500/20 bg-amber-500/10 px-3.5 py-2.5 text-sm leading-relaxed text-amber-700">
              {#if client.command}
                The entry launches
                <code class="[overflow-wrap:anywhere]">{client.command}</code>, not the installed
                NodeSpace CLI.
              {:else}
                The entry names no command to launch.
              {/if}
              If a chat cannot reach NodeSpace, use the installed CLI. Keep the entry if you wrote it
              on purpose.
            </div>
          {/if}
          <div class="flex gap-3">
            {#if client.connected && client.foreignCommand}
              <Button size="sm" onclick={() => changeDesktopConnection(client, true)} disabled={desktopWorking !== null}>
                {desktopWorking?.client === client.client && desktopWorking.connect ? 'Working…' : 'Use the installed CLI'}
              </Button>
            {/if}
            {#if client.connected}
              <Button variant="outline" size="sm" onclick={() => changeDesktopConnection(client, false)} disabled={desktopWorking !== null}>
                {desktopWorking?.client === client.client && !desktopWorking.connect ? 'Working…' : 'Disconnect'}
              </Button>
            {:else}
              <Button size="sm" onclick={() => changeDesktopConnection(client, true)} disabled={desktopWorking !== null || !client.detected || client.problem !== null}>
                {desktopWorking?.client === client.client && desktopWorking.connect ? 'Working…' : 'Connect'}
              </Button>
            {/if}
            {#if client.problem}
              <Button variant="outline" size="sm" onclick={loadDesktopClients}>Check again</Button>
            {/if}
          </div>
        </CardContent>
      </Card>
    {/each}
  {/if}
</div>
