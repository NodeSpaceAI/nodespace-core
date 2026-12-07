import { describe, it, expect, vi } from 'vitest';
import {
  handleDeepLinkRequest,
  INVALID_LINK_MESSAGE,
  NOT_IN_DATABASE_MESSAGE,
  type DeepLinkDeps
} from '$lib/services/deep-link-handler';

const ID = '123e4567-e89b-42d3-a456-426614174000';

function deps(over: Partial<DeepLinkDeps> = {}) {
  return {
    resolveNodeTarget: vi.fn().mockResolvedValue({ nodeId: ID }),
    openInNewTab: vi.fn(),
    showError: vi.fn(),
    ...over
  };
}

describe('handleDeepLinkRequest', () => {
  it('opens a record found in the open database, and only reads to find it', async () => {
    const d = deps();
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(d.resolveNodeTarget).toHaveBeenCalledWith(ID);
    expect(d.openInNewTab).toHaveBeenCalledWith(ID);
    expect(d.showError).not.toHaveBeenCalled();
  });

  it('says so when the record is not in the open database', async () => {
    const d = deps({ resolveNodeTarget: vi.fn().mockResolvedValue(null) });
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(d.showError).toHaveBeenCalledWith(NOT_IN_DATABASE_MESSAGE);
    expect(d.openInNewTab).not.toHaveBeenCalled();
  });

  it('says so when the lookup fails', async () => {
    const d = deps({ resolveNodeTarget: vi.fn().mockRejectedValue(new Error('down')) });
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(d.showError).toHaveBeenCalledWith(NOT_IN_DATABASE_MESSAGE);
    expect(d.openInNewTab).not.toHaveBeenCalled();
  });

  it('shows the malformed-link message for an invalid request', async () => {
    const d = deps();
    await handleDeepLinkRequest({ kind: 'invalid' }, d);
    expect(d.showError).toHaveBeenCalledWith(INVALID_LINK_MESSAGE);
    expect(d.resolveNodeTarget).not.toHaveBeenCalled();
  });

  it('re-checks the id shape of a node request and does not look it up', async () => {
    const d = deps();
    await handleDeepLinkRequest({ kind: 'node', nodeId: 'create/../x' }, d);
    expect(d.showError).toHaveBeenCalledWith(INVALID_LINK_MESSAGE);
    expect(d.resolveNodeTarget).not.toHaveBeenCalled();
    expect(d.openInNewTab).not.toHaveBeenCalled();
  });

  it('does nothing when there is no pending request', async () => {
    const d = deps();
    await handleDeepLinkRequest(null, d);
    expect(d.showError).not.toHaveBeenCalled();
    expect(d.resolveNodeTarget).not.toHaveBeenCalled();
  });
});
