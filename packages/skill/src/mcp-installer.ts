import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  readlinkSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { dirname, resolve } from 'node:path';
import { execFileSync } from 'node:child_process';
import { MCP_CLIENTS } from './mcp-clients.js';
import type { McpClientName } from './mcp-clients.js';

/**
 * Writes/removes a bash-less MCP client's config (e.g. Claude Desktop's
 * `claude_desktop_config.json`) so it launches `nodespace mcp` -- the
 * installer gap ADR-038's Trust Boundary section implies: `installer.ts`
 * already does this for each CLI harness's `SKILL.md` and plugin files, but
 * nothing wrote an MCP client's own config. Mirrors that module's shape
 * (pure `node:fs`, a target list, `{name, ...}[]` results, no npm dependency
 * -- `packages/skill`'s `dependencies` stays `{}`) rather than inventing a
 * parallel one.
 *
 * Deliberately NOT called by `install()`/`uninstall()` in `installer.ts`: per
 * ADR-038's Trust Boundary, this tool must not be registered until a user has
 * explicitly turned it on. The only callers are `install.ts`'s `mcp-*`
 * commands, which run when a user asks for them: through `nodespace mcp
 * install`/`uninstall`/`status` and `nodespace uninstall`
 * (`packages/cli/src/commands/mcp.rs`, `uninstall.rs`), or through the desktop
 * app's first-launch question and its settings
 * (`packages/desktop-app/app-lib/src/desktop_client.rs`). The client config
 * written here is the enablement: the server reads no setting.
 */

export interface McpInstallResult {
  client: McpClientName;
  installed: boolean;
  configPath: string;
  /** Set when `installed` is false and there's a reason worth surfacing. */
  skipReason?: string;
}

export interface McpUninstallResult {
  client: McpClientName;
  removed: boolean;
  configPath: string;
  skipReason?: string;
}

/** What a caller needs to ask about, or show, one client's connection. */
export interface McpClientStatus {
  client: McpClientName;
  displayName: string;
  /** The file a connect or disconnect changes. */
  configPath: string;
  /** The client is installed on this machine. */
  detected: boolean;
  /** The config holds this package's entry. */
  connected: boolean;
  /** The command that entry launches, when it names one. */
  command: string | null;
  /**
   * The entry launches something other than the installed `nodespace`: one
   * written by another build, a CLI that has since moved, or a command written
   * by hand. False when not connected or when the installed CLI is unknown.
   */
  foreignCommand: boolean;
  /** Why the existing config cannot be safely read or changed, if it cannot. */
  problem: string | null;
}

function detectMcpClients(): McpClientName[] {
  return MCP_CLIENTS.filter(client => existsSync(client.detectionDir)).map(client => client.name);
}

/**
 * Resolves the `nodespace` binary's absolute path via `which` (`where.exe` on
 * Windows, which has no `which`), rather than returning the bare command name
 * `isNodespaceBinaryOnPath` checks for. GUI apps on macOS/Linux (Claude
 * Desktop among them) spawn child processes without the interactive shell's
 * `$PATH` -- a bare `"nodespace"` `command` in `claude_desktop_config.json`
 * is a well-known way for an MCP server entry to silently fail to launch.
 * Returns `null` (never throws) when the lookup command itself is unavailable
 * or `nodespace` isn't found.
 */
export function resolveNodespaceBinaryPath(platform: NodeJS.Platform = process.platform): string | null {
  const [command, args] = platform === 'win32' ? ['where.exe', ['nodespace.exe']] : ['which', ['nodespace']];
  try {
    const out = execFileSync(command, args, {
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 3000,
    }).toString();
    return firstPathLine(out);
  } catch {
    return null;
  }
}

/**
 * The first path a lookup printed: `where.exe` prints every match on the
 * `PATH`, one per line with CRLF endings, in the order a shell would run them.
 */
function firstPathLine(out: string): string | null {
  const first = out
    .split(/\r?\n/)
    .map(line => line.trim())
    .find(line => line.length > 0);
  return first ?? null;
}

/**
 * Reads `path` as a JSON object, `{}` when the file doesn't exist (a client
 * that has never had any MCP server configured), or `{}` for a genuinely
 * empty file. Throws (rather than silently discarding real content) on
 * anything that parses but isn't a plain object, or that doesn't parse at
 * all -- a client's own config can hold unrelated settings and other
 * `mcpServers` entries this must not clobber, so a config this can't safely
 * read is a reason to stop, not to overwrite.
 */
function readJsonObject(path: string): Record<string, unknown> {
  if (!existsSync(path)) return {};
  const raw = readFileSync(path, 'utf8').trim();
  if (raw === '') return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (e) {
    throw new Error(
      `could not parse the existing MCP client config at ${path} as JSON: ${(e as Error).message}. ` +
        'Fix or remove it by hand, then re-run.'
    );
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new Error(
      `expected a JSON object at ${path}, got ${Array.isArray(parsed) ? 'an array' : typeof parsed}. ` +
        'Fix or remove it by hand, then re-run.'
    );
  }
  return parsed as Record<string, unknown>;
}

/**
 * The file a write to `path` must land in: `path` itself, or the end of the
 * symlink chain starting there, which need not exist yet.
 */
function writeTarget(path: string): string {
  let current = path;
  for (let hop = 0; hop < 40; hop++) {
    if (!lstatSync(current, { throwIfNoEntry: false })?.isSymbolicLink()) return current;
    // A relative link is relative to the directory the link really sits in,
    // which differs from the lexical one when a parent is itself a symlink.
    current = resolve(realpathSync(dirname(current)), readlinkSync(current));
  }
  throw new Error(`too many symbolic links at ${path}. Fix it by hand, then re-run.`);
}

/**
 * Writes `obj` to `path` via a temp file in the same directory followed by
 * an atomic rename, so a client reading `path` mid-write (or a crash
 * partway through) never sees truncated/partial JSON. A symlinked config is
 * written at its target, and an existing file keeps its permissions: other
 * servers' entries can hold credentials, which a rewrite must not expose.
 */
function writeJsonObjectAtomic(path: string, obj: Record<string, unknown>): void {
  const target = writeTarget(path);
  mkdirSync(dirname(target), { recursive: true });
  const mode = statSync(target, { throwIfNoEntry: false })?.mode;
  const tmpPath = `${target}.tmp-${process.pid}-${Date.now()}`;
  try {
    writeFileSync(tmpPath, JSON.stringify(obj, null, 2) + '\n', { encoding: 'utf8', mode: 0o600 });
    if (mode !== undefined) chmodSync(tmpPath, mode & 0o777);
    renameSync(tmpPath, target);
  } catch (e) {
    rmSync(tmpPath, { force: true });
    throw e;
  }
}

/**
 * The config's `mcpServers` object, empty when the key is absent. Throws when
 * the key holds anything else, which a write here would otherwise discard.
 */
function mcpServersOf(config: Record<string, unknown>, path: string): Record<string, unknown> {
  const existing = config.mcpServers;
  if (existing === undefined) return {};
  if (existing === null || typeof existing !== 'object' || Array.isArray(existing)) {
    throw new Error(`expected "mcpServers" in ${path} to be a JSON object. Fix it by hand, then re-run.`);
  }
  return existing as Record<string, unknown>;
}

/**
 * Configures each detected (or specified) client's `mcpServers` entry to
 * launch `nodespace mcp`, preserving every other key in the client's config
 * (including other MCP servers already registered there) untouched. Skips
 * (with a reason, not a thrown error) a client whose config can't be safely
 * read, or when `nodespace`'s absolute path can't be resolved -- writing a
 * config entry that can never actually launch would be worse than not
 * writing one.
 */
export function installMcp(
  targetClients?: McpClientName[],
  nodespacePath: string | null = resolveNodespaceBinaryPath()
): McpInstallResult[] {
  const clients = targetClients ?? detectMcpClients();
  const results: McpInstallResult[] = [];

  for (const name of clients) {
    const config = MCP_CLIENTS.find(c => c.name === name);
    if (!config) continue;

    if (!nodespacePath) {
      results.push({
        client: name,
        installed: false,
        configPath: config.configPath,
        skipReason: '`nodespace` was not found on $PATH -- install it first, then re-run',
      });
      continue;
    }

    try {
      const existing = readJsonObject(config.configPath);
      const mcpServers = mcpServersOf(existing, config.configPath);
      mcpServers[config.serverKey] = { command: nodespacePath, args: ['mcp'] };
      existing.mcpServers = mcpServers;
      writeJsonObjectAtomic(config.configPath, existing);
      results.push({ client: name, installed: true, configPath: config.configPath });
    } catch (e) {
      results.push({
        client: name,
        installed: false,
        configPath: config.configPath,
        skipReason: (e as Error).message,
      });
    }
  }

  return results;
}

/**
 * Removes this package's entry from each detected (or specified) client's
 * `mcpServers`, leaving every other key -- including other MCP servers --
 * untouched. A client with no config file, or a config with no entry under
 * this package's key, reports `removed: false` with no error: there was
 * nothing to remove, not a failure.
 */
export function uninstallMcp(targetClients?: McpClientName[]): McpUninstallResult[] {
  const clients = targetClients ?? MCP_CLIENTS.map(c => c.name);
  const results: McpUninstallResult[] = [];

  for (const name of clients) {
    const config = MCP_CLIENTS.find(c => c.name === name);
    if (!config) continue;

    if (!existsSync(config.configPath)) {
      results.push({ client: name, removed: false, configPath: config.configPath });
      continue;
    }

    try {
      const existing = readJsonObject(config.configPath);
      const mcpServers = mcpServersOf(existing, config.configPath);
      const present = config.serverKey in mcpServers;
      if (present) {
        delete mcpServers[config.serverKey];
        existing.mcpServers = mcpServers;
        writeJsonObjectAtomic(config.configPath, existing);
      }
      results.push({ client: name, removed: present, configPath: config.configPath });
    } catch (e) {
      results.push({
        client: name,
        removed: false,
        configPath: config.configPath,
        skipReason: (e as Error).message,
      });
    }
  }

  return results;
}

/** The `command` of a server entry, when it is an object that names one. */
function commandOf(entry: unknown): string | null {
  if (entry === null || typeof entry !== 'object' || Array.isArray(entry)) return null;
  const command = (entry as Record<string, unknown>).command;
  return typeof command === 'string' ? command : null;
}

/** Whether two paths name one file: the same text, or the same file once links are followed. */
function sameFile(a: string, b: string): boolean {
  if (a === b) return true;
  try {
    return realpathSync(a) === realpathSync(b);
  } catch {
    return false;
  }
}

/**
 * Every configured client's detection and connection state: a pure read. A
 * config that cannot be read reports a `problem` instead of throwing, since
 * status reporting must not itself crash on a file another tool wrote.
 * `nodespacePath` is the installed CLI an entry is compared with; when absent it
 * is looked up on the PATH, and only if a connected entry needs it. `null`
 * skips the comparison.
 */
export function describeMcpClients(
  targetClients?: McpClientName[],
  nodespacePath?: string | null
): McpClientStatus[] {
  let installed = nodespacePath;
  const installedCli = (): string | null => {
    if (installed === undefined) installed = resolveNodespaceBinaryPath();
    return installed;
  };
  const names = targetClients ?? MCP_CLIENTS.map(c => c.name);
  return MCP_CLIENTS.filter(config => names.includes(config.name)).map(config => {
    const status: McpClientStatus = {
      client: config.name,
      displayName: config.displayName,
      configPath: config.configPath,
      detected: existsSync(config.detectionDir),
      connected: false,
      command: null,
      foreignCommand: false,
      problem: null,
    };
    try {
      const servers = mcpServersOf(readJsonObject(config.configPath), config.configPath);
      status.connected = config.serverKey in servers;
      if (status.connected) {
        status.command = commandOf(servers[config.serverKey]);
        const cli = installedCli();
        status.foreignCommand = cli !== null && (status.command === null || !sameFile(status.command, cli));
      }
    } catch (e) {
      status.problem = (e as Error).message;
    }
    return status;
  });
}

/** Which of `targetClients` (or every configured client) have this package's entry. */
export function checkMcpInstalled(targetClients?: McpClientName[]): McpClientName[] {
  return describeMcpClients(targetClients, null)
    .filter(status => status.connected)
    .map(status => status.client);
}
