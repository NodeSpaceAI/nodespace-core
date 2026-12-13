import { describe, it, expect, afterEach } from 'vitest';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  extractResourceRoot,
  skipReasonText,
  mcpSkipReasonText,
  presentStatusText,
  UP_TO_DATE_TEXT,
  OUT_OF_DATE_TEXT,
  UPDATE_COMMAND,
  PLUGIN_MANAGED_STATUS_TEXT,
} from '../install.js';
import { SHARED_SKILL_FRONTMATTER } from '../agents.js';

/**
 * The environment without the variables that move a harness's home, so a
 * spawned installer touches only the `HOME` a test gives it.
 */
function envWithoutHarnessHomes(): NodeJS.ProcessEnv {
  const {
    CLAUDE_CONFIG_DIR: _claude,
    CODEX_HOME: _codex,
    PI_CODING_AGENT_DIR: _pi,
    XDG_CONFIG_HOME: _xdg,
    ...inherited
  } = process.env;
  return inherited;
}

describe('extractResourceRoot', () => {
  it('returns no resourceRoot and all args unchanged when the flag is absent', () => {
    const { rest, resourceRoot } = extractResourceRoot(['install', 'claude-code']);
    expect(resourceRoot).toBeUndefined();
    expect(rest).toEqual(['install', 'claude-code']);
  });

  it('extracts --resource-root and its value, leaving the remaining args in order', () => {
    const { rest, resourceRoot } = extractResourceRoot([
      'install',
      'claude-code',
      '--resource-root',
      '/path/to/resources/skill'
    ]);
    expect(resourceRoot).toBe('/path/to/resources/skill');
    expect(rest).toEqual(['install', 'claude-code']);
  });

  it('extracts --resource-root when it appears before the positional args', () => {
    const { rest, resourceRoot } = extractResourceRoot([
      '--resource-root',
      '/path/to/resources/skill',
      'install'
    ]);
    expect(resourceRoot).toBe('/path/to/resources/skill');
    expect(rest).toEqual(['install']);
  });

  it('extracts --resource-root with no other args at all', () => {
    const { rest, resourceRoot } = extractResourceRoot(['--resource-root', '/only/this']);
    expect(resourceRoot).toBe('/only/this');
    expect(rest).toEqual([]);
  });

  it('handles a bare --resource-root with no following value without throwing', () => {
    const { rest, resourceRoot } = extractResourceRoot(['install', '--resource-root']);
    // The next token (which doesn't exist) is consumed as the value; there is
    // nothing left to hand `install()` — deliberately not special-cased, this
    // matches every other CLI flag's "you must actually pass a value" shape.
    expect(resourceRoot).toBeUndefined();
    expect(rest).toEqual(['install']);
  });
});

describe('skipReasonText', () => {
  it('names the plugin marketplace when skipReason is plugin-managed', () => {
    const text = skipReasonText({ agent: 'claude-code', installed: [], changed: false, skipReason: 'plugin-managed' });
    expect(text).toBe('already installed via the Claude Code plugin marketplace, not overwriting');
  });

  it('falls back to the generic incomplete-package message otherwise', () => {
    const text = skipReasonText({ agent: 'codex', installed: [], changed: false });
    expect(text).toBe('detected but no files to install (package may be incomplete)');
  });
});

describe('presentStatusText', () => {
  it('formats current harnesses as present, with or without an integration', () => {
    expect(presentStatusText(undefined, true)).toBe('present');
    expect(presentStatusText({ kind: 'plugin', installed: true }, true)).toBe('present, plugin installed');
    expect(presentStatusText({ kind: 'instructions-block', installed: false }, true)).toBe(
      'present, instructions block not installed',
    );
  });

  it('formats out-of-date harnesses with the update command', () => {
    expect(presentStatusText(undefined, false)).toBe(
      `${OUT_OF_DATE_TEXT} (run \`${UPDATE_COMMAND}\` to update)`,
    );
    expect(presentStatusText({ kind: 'plugin', installed: true }, false)).toBe(
      `${OUT_OF_DATE_TEXT}, plugin installed (run \`${UPDATE_COMMAND}\` to update)`,
    );
    expect(presentStatusText({ kind: 'plugin', installed: false }, false)).toBe(
      `${OUT_OF_DATE_TEXT}, plugin not installed (run \`${UPDATE_COMMAND}\` to update)`,
    );
  });
});

describe('mcpSkipReasonText', () => {
  it('passes through a given reason verbatim', () => {
    expect(mcpSkipReasonText('`nodespace` was not found on $PATH')).toBe(
      '`nodespace` was not found on $PATH'
    );
  });

  it('falls back to a generic message when no reason is given', () => {
    expect(mcpSkipReasonText(undefined)).toBe('detected but nothing to configure');
  });
});

// The desktop app reads `mcp-clients` as JSON and passes the binary to write.
describe('the mcp commands the desktop app runs', () => {
  const home = join(tmpdir(), `nodespace-skill-cli-mcp-test-${process.pid}`);
  const appData = join(home, 'AppData', 'Roaming');
  const claudeDir =
    process.platform === 'darwin'
      ? join(home, 'Library', 'Application Support', 'Claude')
      : process.platform === 'win32'
        ? join(appData, 'Claude')
        : join(home, '.config', 'Claude');
  const configPath = join(claudeDir, 'claude_desktop_config.json');

  function run(...args: string[]): string {
    const result = spawnSync('bun', [join(import.meta.dirname, '..', 'install.ts'), ...args], {
      env: {
        ...envWithoutHarnessHomes(),
        HOME: home,
        USERPROFILE: home,
        APPDATA: appData,
        LOCALAPPDATA: join(home, 'AppData', 'Local'),
      },
      encoding: 'utf8',
    });
    expect(result.status).toBe(0);
    return result.stdout;
  }

  afterEach(() => {
    rmSync(home, { recursive: true, force: true });
  });

  it('describes, connects and disconnects a detected client', () => {
    mkdirSync(claudeDir, { recursive: true });
    expect(JSON.parse(run('mcp-clients'))).toEqual([
      {
        client: 'claude-desktop',
        displayName: 'Claude Desktop',
        configPath,
        detected: true,
        connected: false,
        command: null,
        foreignCommand: false,
        problem: null,
      },
    ]);
    expect(existsSync(configPath)).toBe(false);

    run('mcp-install', 'claude-desktop', '--nodespace-path', '/a home/bin/nodespace');
    expect(JSON.parse(readFileSync(configPath, 'utf8')).mcpServers.nodespace).toEqual({
      command: '/a home/bin/nodespace',
      args: ['mcp'],
    });

    expect(run('mcp-uninstall', 'claude-desktop')).toContain('✓ claude-desktop: MCP config removed');
  });

  it('marks a config it cannot change as skipped on uninstall', () => {
    mkdirSync(claudeDir, { recursive: true });
    writeFileSync(configPath, '{ not json', 'utf8');
    expect(run('mcp-uninstall', 'claude-desktop')).toContain('⚠ claude-desktop: could not parse');
  });
});

// A release build runs the compiled installer as `<binary> <subcommand>
// --resource-root <root> <rest>` (`compiled_installer_command` in the desktop
// app's skill_setup.rs), so `--resource-root` sits between the subcommand and the
// client name, and `--nodespace-path` follows the client. The tests above run the
// script order; this one pins the shipped order. HOME is a scratch directory, so
// no real Claude Desktop config is read or written.
describe('the mcp commands in the order the compiled installer is run', () => {
  const home = join(tmpdir(), `nodespace-skill-cli-compiled-test-${process.pid}`);
  const resourceRoot = join(home, 'resources', 'skill');
  const claudeDir =
    process.platform === 'darwin'
      ? join(home, 'Library', 'Application Support', 'Claude')
      : join(home, '.config', 'Claude');
  const configPath = join(claudeDir, 'claude_desktop_config.json');
  const nodespacePath = '/a home/bin/nodespace';

  function runCompiled(subcommand: string, ...rest: string[]): string {
    const result = spawnSync(
      'bun',
      [join(import.meta.dirname, '..', 'install.ts'), subcommand, '--resource-root', resourceRoot, ...rest],
      { env: { ...envWithoutHarnessHomes(), HOME: home, USERPROFILE: home }, encoding: 'utf8' }
    );
    expect(result.stderr).toBe('');
    expect(result.status).toBe(0);
    return result.stdout;
  }

  afterEach(() => {
    rmSync(home, { recursive: true, force: true });
  });

  it('describes, connects and disconnects Claude Desktop', () => {
    mkdirSync(claudeDir, { recursive: true });

    expect(JSON.parse(runCompiled('mcp-clients'))).toEqual([
      {
        client: 'claude-desktop',
        displayName: 'Claude Desktop',
        configPath,
        detected: true,
        connected: false,
        command: null,
        foreignCommand: false,
        problem: null,
      },
    ]);
    expect(existsSync(configPath)).toBe(false);

    const installed = runCompiled('mcp-install', 'claude-desktop', '--nodespace-path', nodespacePath);
    expect(installed).toContain('✓ claude-desktop: MCP config written');
    expect(JSON.parse(readFileSync(configPath, 'utf8')).mcpServers.nodespace).toEqual({
      command: nodespacePath,
      args: ['mcp'],
    });

    expect(JSON.parse(runCompiled('mcp-clients', 'claude-desktop', '--nodespace-path', nodespacePath))).toEqual([
      {
        client: 'claude-desktop',
        displayName: 'Claude Desktop',
        configPath,
        detected: true,
        connected: true,
        command: nodespacePath,
        foreignCommand: false,
        problem: null,
      },
    ]);
    // Compared with another installed CLI, the same entry is not its own.
    expect(JSON.parse(runCompiled('mcp-clients', 'claude-desktop', '--nodespace-path', '/elsewhere/nodespace'))[0])
      .toMatchObject({ connected: true, foreignCommand: true });

    expect(runCompiled('mcp-uninstall', 'claude-desktop')).toContain('✓ claude-desktop: MCP config removed');
    expect(JSON.parse(readFileSync(configPath, 'utf8')).mcpServers?.nodespace).toBeUndefined();
    expect(JSON.parse(runCompiled('mcp-clients'))[0].connected).toBe(false);
  });

  // With one client there is only one to find, so a name read from the wrong
  // place would still work. An unknown name shows the word after
  // `--resource-root <root>` is what is read as the client.
  it('reads the client name that follows the resource root', () => {
    const result = spawnSync(
      'bun',
      [join(import.meta.dirname, '..', 'install.ts'), 'mcp-uninstall', '--resource-root', resourceRoot, 'no-such-client'],
      { env: { ...envWithoutHarnessHomes(), HOME: home, USERPROFILE: home }, encoding: 'utf8' }
    );
    expect(result.status).toBe(1);
    expect(result.stderr).toContain('Unknown MCP client: no-such-client');
  });
});

// `uninstall` needs the resource root for an install that predates the install
// record: the files it must remove are named by the skill that was installed, and
// the compiled installer has no package directory of its own to read them from.
// Run as the real CLI, because the argument plumbing is what is under test; HOME
// points at a scratch directory so nothing outside it is touched.
describe('uninstall --resource-root', () => {
  const home = join(tmpdir(), `nodespace-skill-cli-test-${process.pid}`);

  afterEach(() => {
    rmSync(home, { recursive: true, force: true });
  });

  it('reads the skill being uninstalled from the given resource root', () => {
    const installDir = join(home, '.codex', 'skills', 'nodespace');
    const resourceRoot = join(home, 'resources');
    for (const root of [installDir, resourceRoot]) {
      mkdirSync(join(root, 'references'), { recursive: true });
      writeFileSync(join(root, 'SKILL.md'), 'skill', 'utf8');
      writeFileSync(join(root, 'references', 'only-in-this-skill.md'), 'reference', 'utf8');
    }

    const inherited = envWithoutHarnessHomes();
    const result = spawnSync(
      'bun',
      [join(import.meta.dirname, '..', 'install.ts'), 'uninstall', 'codex', '--resource-root', resourceRoot],
      { env: { ...inherited, HOME: home, USERPROFILE: home }, encoding: 'utf8' }
    );

    expect(result.stderr).toBe('');
    expect(result.status).toBe(0);
    expect(result.stdout).toContain('codex: removed 2 file(s)');
    expect(existsSync(installDir)).toBe(false);
  });
});

// Run as the real CLI: the lines it prints are what `nodespace skill` parses.
describe('the lines the CLI prints', () => {
  const home = join(tmpdir(), `nodespace-skill-cli-lines-test-${process.pid}`);
  const resourceRoot = join(home, 'resources');

  function run(...args: string[]): string {
    const inherited = envWithoutHarnessHomes();
    // The child finds no agent by its command: the machine's own are not the test's.
    // `bun` itself is looked up in the parent's path, so it is named in full.
    const bun = spawnSync('which', ['bun'], { encoding: 'utf8' }).stdout.trim() || 'bun';
    const result = spawnSync(
      bun,
      [join(import.meta.dirname, '..', 'install.ts'), ...args, '--resource-root', resourceRoot],
      { env: { ...inherited, HOME: home, USERPROFILE: home, PATH: join(home, 'no-commands') }, encoding: 'utf8' }
    );
    expect(result.status).toBe(0);
    return result.stdout;
  }

  afterEach(() => {
    rmSync(home, { recursive: true, force: true });
  });

  it('reports a re-run over a current install as up to date', () => {
    mkdirSync(join(home, '.codex'), { recursive: true });
    mkdirSync(resourceRoot, { recursive: true });
    writeFileSync(join(resourceRoot, 'SKILL.md'), 'skill', 'utf8');

    // The skill, and the instructions file the block went into.
    expect(run('install', 'codex')).toContain('✓ codex: installed 2 file(s)');
    expect(run('install', 'codex')).toContain(`✓ codex: ${UP_TO_DATE_TEXT} (2 file(s))`);
  });

  // `nodespace skill status` prints what follows the agent's name as it is.
  it('reports in status whether the plugin or the instructions block is installed', () => {
    for (const dir of ['.codex', join('.pi', 'agent'), join('.config', 'opencode'), join('.gemini', 'antigravity-cli')]) {
      mkdirSync(join(home, dir), { recursive: true });
    }
    mkdirSync(resourceRoot, { recursive: true });
    writeFileSync(join(resourceRoot, 'SKILL.md'), 'skill', 'utf8');
    for (const file of [
      'pi/index.ts',
      'opencode/nodespace.ts',
      'codex/hook.ts',
      'antigravity/hook.ts',
      'shared/nodespace-session.ts',
      'shared/hook-process.ts',
    ]) {
      mkdirSync(join(resourceRoot, 'plugins', file, '..'), { recursive: true });
      writeFileSync(join(resourceRoot, 'plugins', file), '// plugin', 'utf8');
    }
    run('install');

    expect(run('status')).toContain('✓ codex: present, plugin installed');
    expect(run('status')).toContain('✓ pi: present, plugin installed');
    expect(run('status')).toContain('✓ opencode: present, plugin installed');
    expect(run('status')).toContain('✓ antigravity: present, plugin installed');

    rmSync(join(home, '.pi', 'agent', 'extensions'), { recursive: true });
    rmSync(join(home, '.codex', 'nodespace'), { recursive: true });

    expect(run('status')).toContain('✓ pi: present, plugin not installed');
    expect(run('status')).toContain('✓ codex: present, plugin not installed');
  });

  it('reports an out-of-date harness (stale or missing digest) with the update command, and updates it on install', () => {
    mkdirSync(join(home, '.codex'), { recursive: true });
    mkdirSync(join(home, '.gemini', 'antigravity-cli'), { recursive: true });
    mkdirSync(resourceRoot, { recursive: true });
    writeFileSync(join(resourceRoot, 'SKILL.md'), '# Skill v1\n', 'utf8');

    run('install');
    expect(run('status')).toContain('✓ codex: present, plugin not installed');
    expect(run('status')).toContain('✓ antigravity: present, plugin not installed');

    // Simulate a pre-digest copy on Antigravity (front matter without skill_digest).
    const agySkill = join(home, '.gemini', 'config', 'skills', 'nodespace', 'SKILL.md');
    writeFileSync(agySkill, `${SHARED_SKILL_FRONTMATTER}\n# Skill v1\n`, 'utf8');

    const missingDigestStatus = run('status');
    expect(missingDigestStatus).toContain('✓ codex: present, plugin not installed');
    expect(missingDigestStatus).toContain(
      `✓ antigravity: ${OUT_OF_DATE_TEXT}, plugin not installed (run \`${UPDATE_COMMAND}\` to update)`,
    );

    // Simulate a newer shipped SKILL.md so Codex's installed digest now differs.
    writeFileSync(join(resourceRoot, 'SKILL.md'), '# Skill v2\n', 'utf8');
    const staleDigestStatus = run('status');
    expect(staleDigestStatus).toContain(
      `✓ codex: ${OUT_OF_DATE_TEXT}, plugin not installed (run \`${UPDATE_COMMAND}\` to update)`,
    );
    expect(staleDigestStatus).toContain(
      `✓ antigravity: ${OUT_OF_DATE_TEXT}, plugin not installed (run \`${UPDATE_COMMAND}\` to update)`,
    );

    // Reinstalling updates both out-of-date copies; a follow-up install leaves them alone.
    const reinstalled = run('install');
    expect(reinstalled).toContain('✓ codex: installed');
    expect(reinstalled).toContain('✓ antigravity: installed');
    expect(run('status')).toContain('✓ codex: present, plugin not installed');
    expect(run('status')).toContain('✓ antigravity: present, plugin not installed');

    const unchanged = run('install');
    expect(unchanged).toContain(`✓ codex: ${UP_TO_DATE_TEXT}`);
    expect(unchanged).toContain(`✓ antigravity: ${UP_TO_DATE_TEXT}`);
  });

  it('reports a marketplace-managed Claude Code in status as installed that way, not as absent', () => {
    const plugins = join(home, '.claude', 'plugins');
    mkdirSync(plugins, { recursive: true });
    writeFileSync(
      join(plugins, 'installed_plugins.json'),
      JSON.stringify({ plugins: { 'nodespace@some-marketplace': [] } }),
      'utf8'
    );

    const status = run('status', 'claude-code');

    expect(status).toContain(`⚠ claude-code: ${PLUGIN_MANAGED_STATUS_TEXT}`);
    expect(status).not.toContain('not present');
  });
});
