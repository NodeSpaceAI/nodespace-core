/**
 * A desktop MCP client (Claude Desktop) as the `get_desktop_clients` command
 * reports it.
 */
export interface DesktopClientStatus {
  /** The id the connect and disconnect commands take. */
  client: string;
  displayName: string;
  /** The file a connect or disconnect changes. */
  configPath: string;
  /** The client is installed on this machine. */
  detected: boolean;
  /** The config holds NodeSpace's entry. */
  connected: boolean;
  /** The command that entry launches, when it names one. */
  command: string | null;
  /**
   * The entry launches something other than the installed CLI, which Connect
   * would replace. False when not connected or the installed CLI is unknown.
   */
  foreignCommand: boolean;
  /** Why the existing config cannot be safely read or changed, if it cannot. */
  problem: string | null;
  /** Installed, not connected, and the user has not already said no. */
  offer: boolean;
}
