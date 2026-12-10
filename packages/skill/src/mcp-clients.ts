import { existsSync, readdirSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

/**
 * Bash-less MCP clients this package knows how to configure. Claude Desktop
 * is the only one today -- ADR-035 names its Chat tab as the motivating
 * surface (no shell, no `nodespace` CLI reachable any other way). This is
 * deliberately a list, not a hardcoded single case, so a future bash-less
 * client (claude.ai has no local process to configure; a future desktop MCP
 * client would) is an added entry rather than a rewrite.
 */
export type McpClientName = 'claude-desktop';

export interface McpClientConfig {
  name: McpClientName;
  /** The name a person knows the client by. */
  displayName: string;
  /**
   * Directory whose existence signals the client is installed on this
   * machine -- the same detection shape `agents.ts`'s `detectionDir` uses.
   */
  detectionDir: string;
  /** The JSON config file this client reads its MCP server list from. */
  configPath: string;
  /** Key this package's entry is written under in `configPath`'s `mcpServers` object. */
  serverKey: string;
}

/** Where an installed client is found, and the folder holding the config it reads. */
export interface McpClientLocation {
  detectionDir: string;
  configDir: string;
}

const CLAUDE_DESKTOP_CONFIG_FILE = 'claude_desktop_config.json';

/**
 * Prefix of the folder Windows gives the packaged (MSIX) Claude Desktop under
 * `%LOCALAPPDATA%\Packages`: the package name, `_`, then the publisher hash.
 */
const CLAUDE_DESKTOP_PACKAGE_PREFIX = 'Claude_';

/** The packaged Claude Desktop's folder under `packagesDir`, if it is installed. */
function claudeDesktopPackageDir(packagesDir: string): string | null {
  let names: string[];
  try {
    names = readdirSync(packagesDir);
  } catch {
    return null;
  }
  const match = names.filter(name => name.startsWith(CLAUDE_DESKTOP_PACKAGE_PREFIX)).sort()[0];
  return match === undefined ? null : join(packagesDir, match);
}

/**
 * Where Claude Desktop is installed on `platform`, and which folder holds the
 * `claude_desktop_config.json` it reads.
 *
 * On Windows the classic installer keeps it in `%APPDATA%\Claude`. The
 * packaged (MSIX) app runs with its application data redirected: a file it
 * creates under `%APPDATA%` lands in its package's `LocalCache\Roaming`
 * folder, and that private copy hides the real one, while a file that already
 * existed in the real `%APPDATA%` is read and changed in place. So the file it
 * reads is the private copy when there is one, the real one when only that
 * exists, and with neither, a new private copy, which the app reads before the
 * real folder.
 */
export function claudeDesktopLocation(
  platform: NodeJS.Platform,
  home: string,
  env: NodeJS.ProcessEnv
): McpClientLocation {
  if (platform === 'darwin') {
    const dir = join(home, 'Library', 'Application Support', 'Claude');
    return { detectionDir: dir, configDir: dir };
  }
  if (platform === 'win32') {
    const roaming = join(env.APPDATA ?? join(home, 'AppData', 'Roaming'), 'Claude');
    const packages = join(env.LOCALAPPDATA ?? join(home, 'AppData', 'Local'), 'Packages');
    const packageDir = claudeDesktopPackageDir(packages);
    if (packageDir === null) return { detectionDir: roaming, configDir: roaming };
    const privateDir = join(packageDir, 'LocalCache', 'Roaming', 'Claude');
    const onlyRoaming =
      !existsSync(join(privateDir, CLAUDE_DESKTOP_CONFIG_FILE)) && existsSync(join(roaming, CLAUDE_DESKTOP_CONFIG_FILE));
    return { detectionDir: packageDir, configDir: onlyRoaming ? roaming : privateDir };
  }
  // Linux community builds of Claude Desktop use the XDG config convention.
  const dir = join(home, '.config', 'Claude');
  return { detectionDir: dir, configDir: dir };
}

const claudeDesktop = claudeDesktopLocation(process.platform, homedir(), process.env);

export const MCP_CLIENTS: McpClientConfig[] = [
  {
    name: 'claude-desktop',
    displayName: 'Claude Desktop',
    detectionDir: claudeDesktop.detectionDir,
    configPath: join(claudeDesktop.configDir, CLAUDE_DESKTOP_CONFIG_FILE),
    serverKey: 'nodespace',
  },
];
