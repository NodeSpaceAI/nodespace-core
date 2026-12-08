import { sharedNodeStore } from './shared-node-store.svelte';
import { notifyWatchCatchUp } from './event-catch-up';
import { commentsStore } from '$lib/stores/comments.svelte';
import { collectionsState } from '$lib/stores/collections.svelte';
import {
  scheduleCollectionRefresh,
  scheduleSchemaRefresh,
  scheduleAiChatRefresh,
  scheduleSavedQueryRefresh,
  schedulePlayRefresh
} from '$lib/utils/collection-refresh';

/**
 * Bring this window up to date with writes whose events it did not get: a
 * watch stream that reopened, or a write of this window's own that changes
 * what it shows without placing it (a merge). Marks the cache possibly stale,
 * has every open viewer re-read its page (with its backlinks) and every
 * relationship field its edges, reads the shown comments again, and reloads
 * the sidebar lists.
 *
 * A module of its own so a store can call it without importing the sync
 * listener, which imports the database store.
 */
export function catchUpAfterMissedEvents(): void {
  sharedNodeStore.markPossiblyStaleAfterReconnect();
  notifyWatchCatchUp();
  commentsStore.refreshAll();
  scheduleCollectionRefresh(collectionsState.state.selectedCollectionId ?? undefined);
  scheduleSchemaRefresh();
  scheduleAiChatRefresh();
  scheduleSavedQueryRefresh();
  schedulePlayRefresh();
}
