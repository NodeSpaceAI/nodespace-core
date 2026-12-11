// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.

/**
 * Why an upgrade of a database did not finish, in plain words.
 */
export type UpgradeFailureReason =
  'notEnoughSpace' | 'backupFailed' | 'stepFailed' | 'interrupted' | 'restoreFailed';
