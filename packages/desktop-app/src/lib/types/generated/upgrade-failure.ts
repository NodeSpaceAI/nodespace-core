// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.
import type { UpgradeFailureReason } from './upgrade-failure-reason';

/**
 * An upgrade of a database that did not finish. Holds levels, shape hashes,
 * the step number and the error text, and no content of the database.
 */
export type UpgradeFailure = {
  reason: UpgradeFailureReason;
  /**
   * The shape level the database was at.
   */
  fromLevel: number;
  /**
   * The shape level the upgrade was taking it to.
   */
  toLevel: number;
  /**
   * The step that failed, for [`UpgradeFailureReason::StepFailed`].
   */
  step: number | null;
  /**
   * The shape hash the database held before the upgrade.
   */
  hashBefore: string | null;
  /**
   * The shape hash of the level the upgrade was taking it to.
   */
  hashTarget: string;
  /**
   * What went wrong, as the runner reported it.
   */
  error: string;
  /**
   * The verified backup of the database from before the upgrade, when one
   * was made.
   */
  backupPath: string | null;
  /**
   * How many runs in a row were interrupted. The runner retries on its own
   * after the first, and not after the second.
   */
  interruptions: number;
  /**
   * When the upgrade stopped, RFC 3339.
   */
  failedAt: string;
};
