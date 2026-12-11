// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.
import type { IncompatibleDatabaseKind } from './incompatible-database-kind';
import type { UpgradeFailure } from './upgrade-failure';

/**
 * The daemon's default database could not be opened by this version of
 * NodeSpace: it was made by a newer or much older release, holds a shape no
 * release made, or could not be upgraded. The detail says which, and what to
 * do; for a shape no release made, the only way forward is to move the file
 * aside and start with a fresh one.
 */
export type IncompatibleDatabase = {
  /**
   * What kind of refusal this is; decides what the user is told and offered.
   */
  kind: IncompatibleDatabaseKind;
  /**
   * Absolute path of the file the daemon refused: the database for
   * [`IncompatibleDatabaseKind::Schema`], the registry for
   * [`IncompatibleDatabaseKind::Registry`].
   */
  databasePath: string;
  /**
   * Which tables or core types differ and how, for logs and support. Not
   * meant to be shown to a user as the headline.
   */
  detail: string;
  /**
   * When the daemon refused the database, RFC 3339.
   */
  detectedAt: string;
  /**
   * When the refusal is an upgrade that did not finish: why, and what the
   * person can copy to get help. The database is then as it was before the
   * upgrade, and a retry is the way forward, not moving it aside.
   */
  upgradeFailure: UpgradeFailure | null;
};
