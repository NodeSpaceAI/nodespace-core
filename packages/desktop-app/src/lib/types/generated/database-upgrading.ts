// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.

/**
 * An upgrade of a database that is running now. The upgrade runner writes it
 * into a file of its own in the `.nodespace/` state directory's folder
 * `nodespace_proto::socket::upgrading_databases_dir_name` when it starts to
 * change a database, and removes it when the upgrade ends, whatever its
 * outcome. Nothing reads the database until then, so the app reads it to
 * say that the database is being upgraded rather than that the daemon is
 * down or the app hangs.
 */
export type DatabaseUpgrading = {
  /**
   * Absolute path of the database being upgraded.
   */
  databasePath: string;
  /**
   * The shape level the database is at.
   */
  fromLevel: number;
  /**
   * The shape level the upgrade takes it to.
   */
  toLevel: number;
  /**
   * When the upgrade started, RFC 3339.
   */
  startedAt: string;
};
