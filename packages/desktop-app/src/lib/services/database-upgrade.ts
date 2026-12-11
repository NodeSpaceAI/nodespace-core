/**
 * Database upgrade service: what the daemon's upgrade runner leaves for the
 * person once a database has been upgraded, and the backups it keeps.
 *
 * - {@link takeUpgradeNotice} reads the notice of a finished upgrade once:
 *   the daemon removes it as it returns it.
 * - {@link listDatabaseBackups} and {@link deleteDatabaseBackup} show where a
 *   database's backups are and delete one. The daemon refuses to delete the
 *   newest, the copy from before the latest upgrade.
 *
 * - {@link getDatabaseUpgradeFailure} and {@link retryDatabaseUpgradeOf}
 *   read and retry an upgrade of a database that did not finish when it was
 *   opened while the daemon serves (any database but the default at
 *   startup). The default database's failure at startup stops the daemon and
 *   reaches the app through `daemon-status` instead.
 * - {@link upgradeFailureHeadline} and {@link upgradeFailureDetail} are the
 *   words both places tell a failure in.
 */

import { invoke, isTauri } from '@tauri-apps/api/core';
import type { UpgradeFailure } from '$lib/types/generated';

/** An upgrade the daemon made to a database. */
export interface DatabaseUpgradeNotice {
  fromLevel: number;
  toLevel: number;
  /** RFC 3339. */
  upgradedAt: string;
  /** The backup of the database from before the upgrade. */
  backupPath: string;
  /** How many days that backup is kept at least, as the daemon keeps it. */
  keepDays: number;
}

/** A backup the upgrade runner keeps of a database. */
export interface DatabaseBackup {
  name: string;
  path: string;
  /** RFC 3339. */
  takenAt: string;
  /** The shape level the database was at when it was taken. */
  level: number | null;
  sizeBytes: number;
  /** The newest backup, the copy from before the latest upgrade: kept. */
  latest: boolean;
}

/** A database's backups, newest first, and the folder that holds them. */
export interface DatabaseBackups {
  folder: string;
  backups: DatabaseBackup[];
}

/**
 * The notice of the last upgrade of database `id` (the default when `null`),
 * or `null` when there is none to tell. Taking it removes it.
 */
export async function takeUpgradeNotice(id: string | null): Promise<DatabaseUpgradeNotice | null> {
  if (!isTauri()) return null;
  return (await invoke<DatabaseUpgradeNotice | null>('take_upgrade_notice', { id })) ?? null;
}

/** The backups of database `id` (the default when `null`). */
export async function listDatabaseBackups(id: string | null): Promise<DatabaseBackups> {
  if (!isTauri()) return { folder: '', backups: [] };
  return await invoke<DatabaseBackups>('list_database_backups', { id });
}

/**
 * Delete the backup `name` of database `id` (the default when `null`).
 * Rejects with the daemon's reason for the newest backup.
 */
export async function deleteDatabaseBackup(id: string | null, name: string): Promise<string> {
  return await invoke<string>('delete_database_backup', { id, name });
}

/** An upgrade that did not finish, with the report the person can copy. */
export interface DatabaseUpgradeFailure {
  failure: UpgradeFailure;
  report: string;
}

/**
 * The upgrade of database `id` that did not finish, or `null` when the
 * upgrade runner recorded none beside it. Called by the database store,
 * which runs only with the Tauri bridge present.
 */
export async function getDatabaseUpgradeFailure(
  id: string
): Promise<DatabaseUpgradeFailure | null> {
  return (
    (await invoke<DatabaseUpgradeFailure | null>('get_database_upgrade_failure', { id })) ?? null
  );
}

/**
 * Ask for the upgrade of database `id` to be tried again: its failure record
 * goes, and its next open runs the upgrade.
 */
export async function retryDatabaseUpgradeOf(id: string): Promise<void> {
  await invoke('retry_database_upgrade_of', { id });
}

/** Whether the upgrade never started, so the database was not touched. */
export function upgradeNeverStarted(failure: UpgradeFailure): boolean {
  return failure.reason === 'notEnoughSpace' || failure.reason === 'backupFailed';
}

/** The plain reason an upgrade did not finish, or did not run. */
export function upgradeFailureReason(failure: UpgradeFailure): string {
  switch (failure.reason) {
    case 'notEnoughSpace':
      return 'There is not enough free disk space for the backup NodeSpace makes before an upgrade. Free some space, then try again.';
    case 'backupFailed':
      return 'The backup NodeSpace makes before an upgrade could not be made.';
    case 'stepFailed':
      return 'A step of the upgrade failed.';
    case 'interrupted':
      return 'The upgrade was interrupted, as when NodeSpace is quit or the computer turns off.';
    case 'restoreFailed':
      return 'The upgrade did not finish, and the backup could not be put back.';
  }
}

/** The first line that tells a failed upgrade. */
export function upgradeFailureHeadline(failure: UpgradeFailure): string {
  if (upgradeNeverStarted(failure)) return "NodeSpace didn't update your database: no upgrade ran.";
  if (failure.reason === 'restoreFailed') return 'The update of your database did not finish.';
  return 'The update of your database did not finish. Your data is as it was.';
}

/** What follows the headline: the reason, and where the backup is. */
export function upgradeFailureDetail(failure: UpgradeFailure): string {
  const reason = upgradeFailureReason(failure);
  if (upgradeNeverStarted(failure)) return `${reason} Your database is as it was.`;
  if (failure.reason === 'restoreFailed') {
    return `${reason} NodeSpace does not open the database until it is put back; the copy from before the update is at ${failure.backupPath ?? 'an unknown place'}.`;
  }
  return failure.backupPath
    ? `${reason} The backup from before the update is at ${failure.backupPath}.`
    : reason;
}

/** The text that tells the person, once, that their database was upgraded. */
export function upgradeNoticeText(notice: DatabaseUpgradeNotice): string {
  return (
    'NodeSpace updated your database to the new version. A copy of the old one is kept at ' +
    `${notice.backupPath} for ${notice.keepDays} days.`
  );
}
