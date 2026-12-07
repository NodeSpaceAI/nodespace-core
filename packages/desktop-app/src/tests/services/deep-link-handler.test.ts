import { describe, it, expect, vi } from 'vitest';
import {
  handleDeepLinkRequest,
  INVALID_LINK_MESSAGE,
  NOT_IN_DATABASE_MESSAGE,
  NOT_READY_MESSAGE,
  RETRY_DELAYS_MS,
  type DeepLinkDeps
} from '$lib/services/deep-link-handler';

const ID = '123e4567-e89b-42d3-a456-426614174000';

function deps(over: Partial<DeepLinkDeps> = {}) {
  return {
    lookupNode: vi.fn().mockResolvedValue({ status: 'found' }),
    openInNewTab: vi.fn(),
    showError: vi.fn(),
    wait: vi.fn().mockResolvedValue(undefined),
    ...over
  };
}

describe('handleDeepLinkRequest', () => {
  it('opens a record found in the open database, and only reads to find it', async () => {
    const d = deps();
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(d.lookupNode).toHaveBeenCalledWith(ID);
    expect(d.openInNewTab).toHaveBeenCalledWith(ID);
    expect(d.showError).not.toHaveBeenCalled();
  });

  it('says so when the database answers that the record is absent, without retrying', async () => {
    const d = deps({ lookupNode: vi.fn().mockResolvedValue({ status: 'absent' }) });
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(d.showError).toHaveBeenCalledWith(NOT_IN_DATABASE_MESSAGE);
    expect(d.lookupNode).toHaveBeenCalledTimes(1);
    expect(d.openInNewTab).not.toHaveBeenCalled();
  });

  it('waits for a database that is not ready yet and then opens the record', async () => {
    const lookupNode = vi
      .fn()
      .mockResolvedValueOnce({ status: 'failed' })
      .mockRejectedValueOnce(new Error('daemon down'))
      .mockResolvedValueOnce({ status: 'found' });
    const d = deps({ lookupNode });
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(lookupNode).toHaveBeenCalledTimes(3);
    expect(d.wait).toHaveBeenCalledTimes(2);
    expect(d.openInNewTab).toHaveBeenCalledWith(ID);
    expect(d.showError).not.toHaveBeenCalled();
  });

  it('reports the right message when the record is absent after a not-ready start', async () => {
    const lookupNode = vi
      .fn()
      .mockResolvedValueOnce({ status: 'failed' })
      .mockResolvedValueOnce({ status: 'absent' });
    const d = deps({ lookupNode });
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(d.showError).toHaveBeenCalledExactlyOnceWith(NOT_IN_DATABASE_MESSAGE);
  });

  it('gives up after a bounded wait with a not-ready message, never "not in the database"', async () => {
    const d = deps({ lookupNode: vi.fn().mockResolvedValue({ status: 'failed' }) });
    await handleDeepLinkRequest({ kind: 'node', nodeId: ID }, d);
    expect(d.lookupNode).toHaveBeenCalledTimes(RETRY_DELAYS_MS.length + 1);
    expect(d.showError).toHaveBeenCalledExactlyOnceWith(NOT_READY_MESSAGE);
    expect(d.openInNewTab).not.toHaveBeenCalled();
  });

  it('shows the malformed-link message for an invalid request', async () => {
    const d = deps();
    await handleDeepLinkRequest({ kind: 'invalid' }, d);
    expect(d.showError).toHaveBeenCalledWith(INVALID_LINK_MESSAGE);
    expect(d.lookupNode).not.toHaveBeenCalled();
  });

  it('re-checks the id shape of a node request and does not look it up', async () => {
    const d = deps();
    await handleDeepLinkRequest({ kind: 'node', nodeId: 'create/../x' }, d);
    expect(d.showError).toHaveBeenCalledWith(INVALID_LINK_MESSAGE);
    expect(d.lookupNode).not.toHaveBeenCalled();
    expect(d.openInNewTab).not.toHaveBeenCalled();
  });

  it('does nothing when there is no pending request', async () => {
    const d = deps();
    await handleDeepLinkRequest(null, d);
    expect(d.showError).not.toHaveBeenCalled();
    expect(d.lookupNode).not.toHaveBeenCalled();
  });
});
