import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import {
  chmodSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { join } from 'node:path';
import { tmpdir } from 'node:os';

const TMP = join(tmpdir(), `nodespace-mcp-connection-test-${process.pid}`);

vi.mock('node:os', async importOriginal => {
  const actual = await importOriginal<typeof import('node:os')>();
  return { ...actual, homedir: () => TMP };
});
// Windows resolves Claude Desktop's folder from these, not the home folder.
vi.stubEnv('APPDATA', join(TMP, 'AppData', 'Roaming'));
vi.stubEnv('LOCALAPPDATA', join(TMP, 'AppData', 'Local'));

const { MCP_CLIENTS } = await import('../mcp-clients.js');
const { installMcp, uninstallMcp, describeMcpClients } = await import('../mcp-installer.js');

const NODESPACE = '/Users/someone/.nodespace/bin/nodespace';
const claude = MCP_CLIENTS.find(c => c.name === 'claude-desktop')!;
const unix = process.platform !== 'win32';

beforeEach(() => mkdirSync(TMP, { recursive: true }));
afterEach(() => rmSync(TMP, { recursive: true, force: true }));

const seed = (content: string) => {
  mkdirSync(claude.detectionDir, { recursive: true });
  writeFileSync(claude.configPath, content, 'utf8');
};

describe('describeMcpClients', () => {
  it('names the client and the file, and reports an absent client as such', () => {
    expect(describeMcpClients()).toEqual([
      {
        client: 'claude-desktop',
        displayName: 'Claude Desktop',
        configPath: claude.configPath,
        detected: false,
        connected: false,
        command: null,
        foreignCommand: false,
        problem: null,
      },
    ]);
  });

  it('follows detection and connection, writing nothing', () => {
    mkdirSync(claude.detectionDir, { recursive: true });
    expect(describeMcpClients()[0]).toMatchObject({ detected: true, connected: false });
    expect(readdirSync(claude.detectionDir)).toEqual([]);

    installMcp(['claude-desktop'], NODESPACE);
    expect(describeMcpClients()[0]).toMatchObject({ detected: true, connected: true });
  });

  it('reports why a config cannot be read', () => {
    seed('{ not json');
    const [status] = describeMcpClients();
    expect(status.connected).toBe(false);
    expect(status.problem).toContain('could not parse');
  });
});

describe('a config this package must not damage', () => {
  it('is left alone when mcpServers is not an object', () => {
    const content = JSON.stringify({ mcpServers: ['something else'] });
    seed(content);

    expect(installMcp(['claude-desktop'], NODESPACE)[0].skipReason).toContain('"mcpServers"');
    expect(uninstallMcp(['claude-desktop'])[0].skipReason).toContain('"mcpServers"');
    expect(describeMcpClients()[0].problem).toContain('"mcpServers"');
    expect(readFileSync(claude.configPath, 'utf8')).toBe(content);
  });

  it.runIf(unix)('keeps its permissions across a connect and a disconnect', () => {
    seed(JSON.stringify({ mcpServers: { other: { command: 'x', env: { KEY: 'secret' } } } }));
    chmodSync(claude.configPath, 0o600);

    installMcp(['claude-desktop'], NODESPACE);
    expect(statSync(claude.configPath).mode & 0o777).toBe(0o600);
    uninstallMcp(['claude-desktop']);
    expect(statSync(claude.configPath).mode & 0o777).toBe(0o600);
    expect(readdirSync(claude.detectionDir)).toEqual(['claude_desktop_config.json']);
  });

  it.runIf(unix)('is written at its target when it is a symlink', () => {
    mkdirSync(claude.detectionDir, { recursive: true });
    mkdirSync(join(TMP, 'dotfiles'), { recursive: true });
    const real = join(TMP, 'dotfiles', 'claude.json');
    writeFileSync(real, '{}', 'utf8');
    symlinkSync(real, claude.configPath);

    installMcp(['claude-desktop'], NODESPACE);

    expect(lstatSync(claude.configPath).isSymbolicLink()).toBe(true);
    expect(JSON.parse(readFileSync(real, 'utf8')).mcpServers.nodespace.command).toBe(NODESPACE);
  });

  it.runIf(unix)('follows a relative link from the directory the link really sits in', () => {
    // The config directory is itself a link into a deeper tree, so `../` from
    // its real location differs from `../` of its lexical path.
    const realDir = join(TMP, 'dotfiles', 'apps', 'claude');
    mkdirSync(realDir, { recursive: true });
    mkdirSync(join(claude.detectionDir, '..'), { recursive: true });
    symlinkSync(realDir, claude.detectionDir);
    const real = join(TMP, 'dotfiles', 'apps', 'real.json');
    writeFileSync(real, '{}', 'utf8');
    symlinkSync('../real.json', claude.configPath);

    installMcp(['claude-desktop'], NODESPACE);

    expect(JSON.parse(readFileSync(real, 'utf8')).mcpServers.nodespace.command).toBe(NODESPACE);
    expect(describeMcpClients()[0].connected).toBe(true);
  });
});
