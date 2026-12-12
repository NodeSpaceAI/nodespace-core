/**
 * The live side of an ACP chat, backed by the daemon: an
 * {@link AcpSessionSource} for one `ai-chat-acp` node.
 *
 * The daemon owns the session (the agent process, its messages, its pending
 * permission). This source streams the session's live state, and its
 * controls call the daemon. A chat whose session is not running can be
 * started or reopened from here; the first message sent to such a chat
 * starts its session.
 */

import { Channel } from '@tauri-apps/api/core';
import * as tauriCommands from '$lib/services/tauri-commands';
import type { AcpStateMessage, AcpSessionState } from '$lib/services/tauri-commands';
import type {
  AcpPermissionOutcome,
  AcpPermissionRequest,
  AcpSessionSource,
  AcpSessionUsage
} from '$lib/types/acp-session';
import type { AiChatToolKind } from '$lib/types/ai-chat-node';
import { toError } from '$lib/types/errors';
import { createLogger } from '$lib/utils/logger';

const log = createLogger('AcpLiveSession');

export class AcpLiveSession implements AcpSessionSource {
  pendingPermission = $state<AcpPermissionRequest | null>(null);
  turnRunning = $state(false);
  usage = $state<AcpSessionUsage | null>(null);
  error = $state<string | null>(null);
  running = $state(false);
  /** A start or a resume is under way. */
  starting = $state(false);

  private streamId: string | null = null;
  private disposed = false;

  /**
   * @param nodeId the chat
   * @param hasStoredSession whether the chat holds a session id to reopen
   */
  constructor(
    private readonly nodeId: string,
    private readonly hasStoredSession: () => boolean
  ) {}

  /** Follows the chat's running session, if one runs. */
  async attach(): Promise<void> {
    if (this.disposed || this.streamId) return;
    const channel = new Channel<AcpStateMessage>();
    channel.onmessage = (message) => this.onMessage(message);
    try {
      const streamId = await tauriCommands.acpStreamSession(this.nodeId, channel);
      if (this.disposed) {
        await tauriCommands.acpStopStateStream(streamId);
        return;
      }
      this.streamId = streamId;
    } catch (err) {
      log.warn('Failed to follow the session', { error: toError(err).message });
    }
  }

  /** Stops following the session; the session itself keeps running. */
  dispose(): void {
    this.disposed = true;
    const streamId = this.streamId;
    this.streamId = null;
    if (streamId) void tauriCommands.acpStopStateStream(streamId).catch(() => {});
  }

  private onMessage(message: AcpStateMessage): void {
    if (message.kind === 'closed') {
      this.streamId = null;
      this.running = false;
      this.turnRunning = false;
      this.pendingPermission = null;
      return;
    }
    this.apply(message.state);
  }

  private apply(state: AcpSessionState): void {
    this.running = state.running;
    this.turnRunning = state.turnRunning;
    this.usage = state.usage;
    // Why a session ended (`state.error`) is not copied into `error`: the
    // daemon stores it as a system message of the chat, which the viewer
    // already lists. `error` holds only what no message records: a start,
    // a resume or a prompt the daemon refused.
    const pending = state.pendingPermission;
    this.pendingPermission = pending
      ? {
          requestId: pending.requestId,
          toolCallId: pending.toolCallId,
          toolTitle: pending.toolTitle,
          toolKind: pending.toolKind as AiChatToolKind,
          options: pending.options.map((option) => ({ ...option }))
        }
      : null;
  }

  private async open(resume: boolean): Promise<void> {
    if (this.starting) return;
    this.starting = true;
    this.error = null;
    try {
      await tauriCommands.acpStartSession({ nodeId: this.nodeId, resume });
      this.running = true;
      this.streamId = null;
      await this.attach();
    } catch (err) {
      this.error = toError(err).message;
      throw err;
    } finally {
      this.starting = false;
    }
  }

  async startSession(): Promise<void> {
    await this.open(false);
  }

  async resumeSession(): Promise<void> {
    await this.open(true);
  }

  /** Sends the message the viewer has stored; starts the session first when none runs. */
  async sendPrompt(text: string): Promise<void> {
    if (!this.running) await this.open(this.hasStoredSession());
    this.error = null;
    // Raised before the call: the state stream may report the turn ended
    // before the call returns, and from here on the stream drives it.
    this.turnRunning = true;
    try {
      await tauriCommands.acpSendPrompt(this.nodeId, text);
    } catch (err) {
      this.turnRunning = false;
      throw err;
    }
  }

  async cancelTurn(): Promise<void> {
    await tauriCommands.acpCancelTurn(this.nodeId);
  }

  async answerPermission(requestId: string, outcome: AcpPermissionOutcome): Promise<void> {
    const optionId = outcome === 'cancelled' ? null : outcome.selected;
    await tauriCommands.acpAnswerPermission(this.nodeId, requestId, optionId);
    if (this.pendingPermission?.requestId === requestId) this.pendingPermission = null;
  }

  async endSession(): Promise<void> {
    await tauriCommands.acpEndSession(this.nodeId);
  }
}
