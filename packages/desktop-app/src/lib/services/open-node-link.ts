/**
 * Opens the node a `nodespace://` link names, wherever in the app the link
 * comes from: one the operating system delivers (`app-shell.svelte`) or one
 * clicked in an agent's terminal (`pty-terminal.svelte`). Both go through
 * {@link handleDeepLinkRequest}, so a node that is not in the open database,
 * or a database that is not ready, is reported the same way.
 */
import { statusBar } from '$lib/stores/status-bar.svelte';
import {
  handleDeepLinkRequest,
  type DeepLinkDeps,
  type DeepLinkRequest
} from '$lib/services/deep-link-handler';

const inAppDeps: DeepLinkDeps = {
  lookupNode: async (id) => {
    const { getNavigationService } = await import('$lib/services/navigation-service');
    return getNavigationService().lookupNodeTarget(id);
  },
  openInNewTab: (id) => {
    import('$lib/services/navigation-service').then(({ getNavigationService }) => {
      getNavigationService().navigateToNode(id, true);
    });
  },
  showError: (message) => statusBar.error(message)
};

/** Act on one link request in this app: open the node in a new tab, or say why not. */
export function openDeepLinkRequest(request: DeepLinkRequest | null): Promise<void> {
  return handleDeepLinkRequest(request, inAppDeps);
}

/** Open the node `nodeId` names, as a link to it would. */
export function openNodeLink(nodeId: string): Promise<void> {
  return openDeepLinkRequest({ kind: 'node', nodeId });
}
