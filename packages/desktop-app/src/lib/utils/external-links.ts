/**
 * External Links Utility
 *
 * Handles opening external URLs (http/https, and mailto: through `openUrl`) with
 * the system default handler. Uses Tauri's opener plugin when running in Tauri,
 * falls back to window.open in browser mode.
 */

import { createLogger } from './logger';

const log = createLogger('ExternalLinks');

/**
 * Check if running in Tauri environment
 */
function isTauri(): boolean {
  return (
    typeof window !== 'undefined' &&
    !!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__
  );
}

/**
 * Open a URL with the system's default handler: a web page in the browser, a
 * `mailto:` link in the mail client.
 *
 * @param url - The URL to open (must be http://, https:// or mailto:)
 * @returns Promise that resolves when the URL is opened, or rejects with an error
 */
export async function openUrl(url: string): Promise<void> {
  // Validate URL protocol
  if (!url.startsWith('http://') && !url.startsWith('https://') && !url.startsWith('mailto:')) {
    throw new Error(`Invalid URL protocol. Expected http://, https:// or mailto:, got: ${url}`);
  }

  if (isTauri()) {
    // Use Tauri opener plugin
    const { openUrl: tauriOpenUrl } = await import('@tauri-apps/plugin-opener');
    log.debug(`Opening URL in system browser: ${url}`);
    await tauriOpenUrl(url);
  } else {
    // Browser mode fallback - open in new tab
    log.debug(`Opening URL in new tab (browser mode): ${url}`);
    window.open(url, '_blank', 'noopener,noreferrer');
  }
}

/**
 * Check if a URL is an external link (http/https)
 */
export function isExternalUrl(url: string): boolean {
  return url.startsWith('http://') || url.startsWith('https://');
}

/**
 * Check if a URL is a nodespace link
 */
export function isNodespaceUrl(url: string): boolean {
  return url.startsWith('nodespace://');
}

/**
 * Extract the target node id from a `nodespace://` href.
 *
 * Accepts the formats emitted across the app:
 * - `nodespace://uuid`
 * - `nodespace://node/uuid` (full URI form)
 * - trailing query params (`?hierarchy=true`, `?deleted=true`) are stripped
 *
 * @returns the trimmed node id, or `null` when the href is not a nodespace
 *          link or carries no id.
 */
export function extractNodeIdFromHref(href: string): string | null {
  if (!isNodespaceUrl(href)) return null;

  let nodeId = href.slice('nodespace://'.length);

  // Full-URI form: nodespace://node/uuid
  if (nodeId.startsWith('node/')) {
    nodeId = nodeId.slice('node/'.length);
  }

  // Drop query params (e.g. ?hierarchy=true, ?deleted=true)
  const queryIndex = nodeId.indexOf('?');
  if (queryIndex !== -1) {
    nodeId = nodeId.slice(0, queryIndex);
  }

  nodeId = nodeId.trim();
  return nodeId === '' ? null : nodeId;
}

/** Longest external link accepted; a real node link is under 60 characters. */
const MAX_EXTERNAL_LINK_LENGTH = 256;

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const DATE_ID_PATTERN = /^\d{4}-\d{2}-\d{2}$/;

/**
 * Whether `id` has the shape of a node id: a UUID, or a virtual date id
 * (`YYYY-MM-DD`, a real calendar date). Shape only; it says nothing about
 * whether such a node exists.
 */
export function isValidNodeIdShape(id: string): boolean {
  if (UUID_PATTERN.test(id)) return true;
  if (!DATE_ID_PATTERN.test(id)) return false;
  const date = new Date(`${id}T00:00:00Z`);
  return !Number.isNaN(date.getTime()) && date.toISOString().slice(0, 10) === id;
}

/**
 * Strictly parse a `nodespace://` link that arrived from outside the app.
 *
 * Anyone can send such a link, so unlike {@link extractNodeIdFromHref} this
 * accepts only `nodespace://<id>` and `nodespace://node/<id>` (one trailing
 * slash tolerated), where `<id>` passes {@link isValidNodeIdShape}. The scheme
 * is case-insensitive. Everything after a `?` is dropped unread: a query string
 * is never acted on. Anything else (userinfo, port, extra path, fragment,
 * percent-encoding, whitespace or control characters, over-long input) is
 * rejected. The Rust side applies the same rule before the webview is told.
 *
 * @returns the node id (UUIDs lower-cased), or `null` when the link is rejected.
 */
export function parseExternalNodespaceUrl(raw: string): string | null {
  if (raw.length === 0 || raw.length > MAX_EXTERNAL_LINK_LENGTH || raw.includes('#')) return null;

  const scheme = 'nodespace://';
  if (raw.slice(0, scheme.length).toLowerCase() !== scheme) return null;

  let rest = raw.slice(scheme.length);
  const queryIndex = rest.indexOf('?');
  if (queryIndex !== -1) rest = rest.slice(0, queryIndex);

  if (rest.endsWith('/')) rest = rest.slice(0, -1);
  if (rest.startsWith('node/')) rest = rest.slice('node/'.length);

  return isValidNodeIdShape(rest) ? rest.toLowerCase() : null;
}
