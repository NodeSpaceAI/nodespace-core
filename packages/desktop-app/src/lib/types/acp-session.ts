/**
 * The live side of an ACP chat, as the viewer sees it.
 *
 * What is stored (messages, `session_status`, `session_id`) comes from the
 * chat's nodes. What exists only while a session runs is held in memory by
 * whatever drives the session and handed to the viewer as an
 * {@link AcpSessionSource}: the pending permission request, whether a turn is
 * running, the context usage and the controls. A viewer given no source is a
 * read-only view of the stored conversation.
 */

import type { AiChatToolKind } from './ai-chat-node';

/** What an option of a permission request does, as the agent classifies it. */
export type AcpPermissionOptionKind =
  | 'allow_once'
  | 'allow_always'
  | 'reject_once'
  | 'reject_always';

export interface AcpPermissionOption {
  optionId: string;
  name: string;
  kind: AcpPermissionOptionKind;
}

/** A request the agent is blocked on. In memory only; never stored. */
export interface AcpPermissionRequest {
  requestId: string;
  toolCallId?: string;
  toolTitle: string;
  toolKind?: AiChatToolKind;
  /** Every option the agent offered; the card shows only the once-only ones. */
  options: AcpPermissionOption[];
}

/** The answer to a permission request. */
export type AcpPermissionOutcome = { selected: string } | 'cancelled';

export interface AcpSessionUsage {
  /** Tokens in the context window. */
  used: number;
  /** The context window's size. */
  size: number;
}

/** The software project whose checkout every session of the chat runs in. */
export interface AcpChatProject {
  id: string;
  title: string;
}

/** The task every session of the chat works on. */
export interface AcpChatTask {
  id: string;
  title: string;
}

/**
 * The project the chat's first session is started for, chosen in the viewer
 * while the chat has none. Once a start names it, it is the chat's project.
 */
export interface AcpLaunchChoice {
  /** The chosen software project; null runs the session in the chat's private folder. */
  projectId: string | null;
  /** The project's folder to store for this machine; null keeps the one it has. */
  folder: string | null;
  /** False while a project is chosen and its folder is not named yet. */
  ready: boolean;
}

/**
 * The running session's state and controls. Getters are reactive.
 *
 * The source clears `pendingPermission` when the session ends or the turn is
 * stopped: a request is valid only while its agent process waits on it. The
 * viewer also shows no card for an ended session, as a second guard.
 */
export interface AcpSessionSource {
  readonly pendingPermission: AcpPermissionRequest | null;
  readonly turnRunning: boolean;
  readonly usage: AcpSessionUsage | null;
  /** A problem the session reports (the agent exited, sign-in is needed). */
  readonly error: string | null;
  /**
   * Whether an agent process runs for the chat now. A source that does not
   * know leaves it undefined, and the viewer then trusts the chat's stored
   * status alone.
   */
  readonly running?: boolean;
  /**
   * The chat's stored project, null when it has none. Undefined while it is
   * not known, or when the source does not offer projects.
   */
  readonly project?: AcpChatProject | null;
  /**
   * The chat's stored task, null when it has none. Undefined while it is not
   * known, or when the source does not offer tasks.
   */
  readonly task?: AcpChatTask | null;
  /** What the next start of a chat with no project and no session names. */
  readonly launch?: AcpLaunchChoice;
  /** Choose the project the chat's first session runs in. */
  chooseLaunch?(choice: AcpLaunchChoice): void;
  /** Each control is present only when the session supports it. */
  sendPrompt?(text: string): Promise<void>;
  cancelTurn?(): Promise<void>;
  answerPermission?(requestId: string, outcome: AcpPermissionOutcome): Promise<void>;
  endSession?(): Promise<void>;
  resumeSession?(): Promise<void>;
  /** Start a new session on the chat; the agent does not remember an earlier one. */
  startSession?(): Promise<void>;
}
