/**
 * Tauri System Commands — non-node Tauri IPC wrappers.
 *
 * Node-CRUD operations were removed in C1a; use backendAdapter directly.
 */

import type { LocalAgentStatus } from '$lib/types/agent-types';
import { Channel, invoke } from '@tauri-apps/api/core';

// ============================================================================
// Local Agent Commands
// ============================================================================

export async function localAgentStatus(): Promise<LocalAgentStatus> {
  return invoke<LocalAgentStatus>('local_agent_status');
}

export async function localAgentCancelTurn(nodeId: string): Promise<void> {
  return invoke<void>('local_agent_cancel_turn', { nodeId });
}

/**
 * Answer a remote-tool confirmation. `requestId` and `digest` are the ones the
 * daemon put on the card, sent back unchanged. Resolves to whether the daemon
 * accepted the answer (a refusal gives no reason).
 */
export async function localAgentAnswerConfirmation(
  nodeId: string,
  requestId: string,
  digest: string,
  allow: boolean
): Promise<boolean> {
  return invoke<boolean>('local_agent_answer_confirmation', { nodeId, requestId, digest, allow });
}

/**
 * Open a chat bound to a node (ADR-100 §1) and return its id. The daemon
 * creates the chat, its pins to the node and the skill for its type, and its
 * opening message; `model` is the model the chat starts on. A node whose type
 * supplies no describer, skill and options is refused.
 */
export async function localAgentOpenBoundChat(
  nodeId: string,
  model?: { provider: string; model: string } | null
): Promise<string> {
  const args = { nodeId, provider: model?.provider ?? null, model: model?.model ?? null };
  return invoke<string>('local_agent_open_bound_chat', args);
}

// ============================================================================
// Chat Model Management Commands
// ============================================================================

/** Lifecycle status of a catalog model (tagged union from the daemon). */
export interface ChatModelStatus {
  status: 'not_downloaded' | 'downloading' | 'verifying' | 'ready' | 'loaded' | 'error';
  [key: string]: unknown;
}

/**
 * A model entry from `chat_model_list`. Built-in (GGUF) and remotely-served
 * (OpenAI-compatible) models are
 * merged into one list, distinguished by `backend`. Shape matches the daemon's
 * `chat_model_list` command output (camelCase).
 */
export interface ChatModelEntry {
  id: string;
  name: string;
  backend: 'gguf' | 'openai-compat';
  status: ChatModelStatus;
  sizeBytes: number;
  quantization: string;
  minMemoryGb: number;
}

/**
 * List catalog + discovered models.
 *
 * The daemon caches OpenAI-compat endpoint discovery for a short TTL so the
 * model selector's several mount-time callers don't each re-query every
 * endpoint (see `OPENAI_COMPAT_DISCOVERY_CACHE_TTL` in the daemon's
 * `local_agent_service.rs`). Pass `forceRefresh: true` to bypass a fresh
 * cache hit — used by the explicit "Refresh remote models" action in
 * Settings; every other call site should omit it and accept a cache hit.
 */
export async function chatModelList(forceRefresh = false): Promise<ChatModelEntry[]> {
  return invoke<ChatModelEntry[]>('chat_model_list', { forceRefresh });
}

export async function chatModelRecommended(): Promise<string> {
  return invoke<string>('chat_model_recommended');
}

export async function chatModelDownload(modelId: string): Promise<void> {
  return invoke<void>('chat_model_download', { modelId });
}

export async function chatModelCancelDownload(modelId: string): Promise<void> {
  return invoke<void>('chat_model_cancel_download', { modelId });
}

export async function chatModelDelete(modelId: string): Promise<void> {
  return invoke<void>('chat_model_delete', { modelId });
}

export async function chatModelLoad(modelId: string): Promise<void> {
  return invoke<void>('chat_model_load', { modelId });
}

export async function chatModelUnload(): Promise<void> {
  return invoke<void>('chat_model_unload');
}

export async function getSystemRamGb(): Promise<number> {
  return invoke<number>('get_system_ram_gb');
}

export async function ensureModelReady(modelId: string): Promise<boolean> {
  return invoke<boolean>('ensure_model_ready', { modelId });
}

// ============================================================================
// PTY Agent Session Commands
// ============================================================================

export interface PtyLaunchInput {
  agentType: string;
  prompt?: string | null;
  cols: number;
  rows: number;
  /**
   * ID of the `ai-chat-pty` node this PTY session is a view onto (ADR-088).
   * When set, the session's end is recorded on this node instead of a new one.
   * Omit to launch a session not bound to a node (nothing is then written).
   */
  nodeId?: string | null;
  /**
   * ID of the project the session is launched for (ADR-093 §8). The session
   * runs in that project's folder on this machine. Omit to run it in a private
   * session folder.
   */
  projectId?: string | null;
  /**
   * The project's folder on this machine, when it is being set or changed: an
   * absolute path to an existing directory. The daemon checks it and stores it
   * on the project before the session starts.
   */
  projectFolder?: string | null;
  /** ID of the task the session is launched to work on. */
  taskId?: string | null;
}

export interface PtyLaunchResult {
  sessionId: string;
  createdAt: number;
  /** The directory the session runs in. */
  workingDir: string;
}

export interface PtySessionInfo {
  sessionId: string;
  agentType: string;
  startedAt: number;
  /** The `ai-chat-pty` node the session was launched for, if any. */
  nodeId?: string | null;
}

export interface PtyListSessionsResult {
  sessions: PtySessionInfo[];
  count: number;
}

export interface PtyTerminateResult {
  sessionId: string;
  wasRunning: boolean;
}

export type PtyOutputMessage =
  | ArrayBuffer
  | { kind: 'dropped'; droppedChunks: number }
  | { kind: 'closed' };

export async function ptyLaunchSession(input: PtyLaunchInput): Promise<PtyLaunchResult> {
  return invoke<PtyLaunchResult>('launch_session', { input });
}

export async function ptyStreamOutput(
  sessionId: string,
  onOutput: Channel<PtyOutputMessage>
): Promise<string> {
  return invoke<string>('stream_output', { sessionId, onOutput });
}

export async function ptyStopStreamOutput(streamId: string): Promise<void> {
  return invoke<void>('stop_stream_output', { streamId });
}

export async function ptyWriteInput(sessionId: string, data: number[]): Promise<number> {
  return invoke<number>('write_input', { sessionId, data });
}

export async function ptyResizeTerminal(
  sessionId: string,
  cols: number,
  rows: number
): Promise<void> {
  return invoke<void>('resize_terminal', { sessionId, cols, rows });
}

export async function ptyTerminateSession(sessionId: string): Promise<PtyTerminateResult> {
  return invoke<PtyTerminateResult>('terminate_session', { sessionId });
}

export async function ptyListSessions(): Promise<PtyListSessionsResult> {
  return invoke<PtyListSessionsResult>('list_sessions');
}

// ============================================================================
// PTY Agent Availability Commands
// ============================================================================

export interface AgentAvailabilityInfo {
  agentType: string;
  binary: string;
  binaryFound: boolean;
  authFound: boolean;
  binaryPath: string | null;
  installHint: string | null;
}

export interface CheckAvailabilityResult {
  agents: AgentAvailabilityInfo[];
}

export async function ptyCheckAgentAvailability(): Promise<CheckAvailabilityResult> {
  return invoke<CheckAvailabilityResult>('check_agent_availability');
}

// ============================================================================
// ACP Session Commands
// ============================================================================

export interface AcpStartInput {
  /** The `ai-chat-acp` node the session is for. */
  nodeId: string;
  /** Reopen the session the node's `sessionId` names; false starts a new one. */
  resume: boolean;
  /**
   * The software project the session runs in, stored as the chat's project.
   * Omit to use the chat's stored project, or its private folder when it has
   * none. A resume refuses a project other than the stored one.
   */
  projectId?: string | null;
  taskId?: string | null;
  /** The project's folder on this machine, when it is being set or changed. */
  projectFolder?: string | null;
}

export interface AcpStartResult {
  sessionId: string;
  workingDir: string;
  resumed: boolean;
}

export interface AcpStatePermissionOption {
  optionId: string;
  name: string;
  /** Only once-only options are sent. */
  kind: 'allow_once' | 'reject_once';
}

export interface AcpStatePermissionRequest {
  /** The daemon's request id, as text so it survives a JavaScript number. */
  requestId: string;
  toolCallId: string;
  toolTitle: string;
  toolKind: string;
  options: AcpStatePermissionOption[];
}

/** One snapshot of a running session's live state. */
export interface AcpSessionState {
  running: boolean;
  turnRunning: boolean;
  pendingPermission: AcpStatePermissionRequest | null;
  usage: { used: number; size: number } | null;
  error: string | null;
}

export type AcpStateMessage = { kind: 'state'; state: AcpSessionState } | { kind: 'closed' };

export interface AcpAgentAvailability {
  agent: string;
  name: string;
  programFound: boolean;
  loginFound: boolean;
  notReady: string | null;
}

export async function acpStartSession(input: AcpStartInput): Promise<AcpStartResult> {
  return invoke<AcpStartResult>('start_acp_session', { input });
}

export async function acpSendPrompt(nodeId: string, text: string): Promise<void> {
  return invoke<void>('send_acp_prompt', { nodeId, text });
}

export async function acpCancelTurn(nodeId: string): Promise<void> {
  return invoke<void>('cancel_acp_turn', { nodeId });
}

/** Answer with a once-only option, or as cancelled when `optionId` is null. */
export async function acpAnswerPermission(
  nodeId: string,
  requestId: string,
  optionId: string | null
): Promise<void> {
  return invoke<void>('answer_acp_permission', { nodeId, requestId, optionId });
}

export async function acpEndSession(nodeId: string): Promise<void> {
  return invoke<void>('end_acp_session', { nodeId });
}

/** Stream the chat's session state; returns the id `acpStopStateStream` takes. */
export async function acpStreamSession(
  nodeId: string,
  onState: Channel<AcpStateMessage>
): Promise<string> {
  return invoke<string>('stream_acp_session', { nodeId, onState });
}

export async function acpStopStateStream(streamId: string): Promise<void> {
  return invoke<void>('stop_acp_state_stream', { streamId });
}

export async function acpCheckAgents(): Promise<AcpAgentAvailability[]> {
  return invoke<AcpAgentAvailability[]>('check_acp_agents');
}

