/**
 * The software projects an agent session can be started for. Only a software
 * project has a folder on this machine for a session to run in, so a plain
 * project is not one of them.
 */

import { backendAdapter } from '$lib/services/backend-adapter';
import type { SoftwareProjectNode } from '$lib/types/software-project-node';

/** Every software project, with the types that extend it: each is one a start accepts. */
export async function loadSoftwareProjects(): Promise<SoftwareProjectNode[]> {
  const nodes = await backendAdapter.queryNodes({ nodeType: 'software-project' });
  return Array.isArray(nodes) ? (nodes as unknown as SoftwareProjectNode[]) : [];
}
