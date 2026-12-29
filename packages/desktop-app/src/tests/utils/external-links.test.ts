/**
 * Unit tests for External Links Utility
 *
 * Tests link handling functionality including:
 * - URL validation for external links
 * - Protocol detection (http, https, nodespace)
 * - Opening links in system browser (Tauri) or new tab (browser)
 */

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
const { tauriOpenUrl } = vi.hoisted(() => ({ tauriOpenUrl: vi.fn() }));

vi.mock('@tauri-apps/plugin-opener', () => ({ openUrl: tauriOpenUrl }));

import {
  openUrl,
  isExternalUrl,
  isNodespaceUrl,
  extractNodeIdFromHref,
  parseExternalNodespaceUrl
} from '$lib/utils/external-links';

describe('External Links Utility - URL Detection', () => {
  describe('isExternalUrl', () => {
    it('returns true for http URLs', () => {
      expect(isExternalUrl('http://example.com')).toBe(true);
      expect(isExternalUrl('http://localhost:3000')).toBe(true);
      expect(isExternalUrl('http://sub.domain.com/path')).toBe(true);
    });

    it('returns true for https URLs', () => {
      expect(isExternalUrl('https://example.com')).toBe(true);
      expect(isExternalUrl('https://secure.site.com/api/v1')).toBe(true);
      expect(isExternalUrl('https://github.com/user/repo')).toBe(true);
    });

    it('returns false for nodespace URLs', () => {
      expect(isExternalUrl('nodespace://abc-123')).toBe(false);
      expect(isExternalUrl('nodespace://node/abc-123')).toBe(false);
    });

    it('returns false for other protocols', () => {
      expect(isExternalUrl('file:///path/to/file')).toBe(false);
      expect(isExternalUrl('mailto:user@example.com')).toBe(false);
      expect(isExternalUrl('ftp://server.com')).toBe(false);
    });

    it('returns false for relative URLs', () => {
      expect(isExternalUrl('/path/to/page')).toBe(false);
      expect(isExternalUrl('./relative/path')).toBe(false);
      expect(isExternalUrl('../parent/path')).toBe(false);
    });

    it('returns false for empty or invalid strings', () => {
      expect(isExternalUrl('')).toBe(false);
      expect(isExternalUrl('not-a-url')).toBe(false);
      expect(isExternalUrl('httpnot://valid')).toBe(false);
    });
  });

  describe('isNodespaceUrl', () => {
    it('returns true for nodespace URLs', () => {
      expect(isNodespaceUrl('nodespace://abc-123')).toBe(true);
      expect(isNodespaceUrl('nodespace://node/abc-123')).toBe(true);
      expect(isNodespaceUrl('nodespace://2025-01-15')).toBe(true);
    });

    it('returns false for http/https URLs', () => {
      expect(isNodespaceUrl('http://example.com')).toBe(false);
      expect(isNodespaceUrl('https://example.com')).toBe(false);
    });

    it('returns false for other protocols', () => {
      expect(isNodespaceUrl('file:///path')).toBe(false);
      expect(isNodespaceUrl('mailto:user@example.com')).toBe(false);
    });

    it('returns false for empty or invalid strings', () => {
      expect(isNodespaceUrl('')).toBe(false);
      expect(isNodespaceUrl('nodespacebutnotprotocol')).toBe(false);
    });
  });

  describe('extractNodeIdFromHref', () => {
    it('extracts the id from the standard form', () => {
      expect(extractNodeIdFromHref('nodespace://abc-123')).toBe('abc-123');
      expect(extractNodeIdFromHref('nodespace://2025-01-15')).toBe('2025-01-15');
    });

    it('extracts the id from the full-URI (node/) form', () => {
      expect(extractNodeIdFromHref('nodespace://node/abc-123')).toBe('abc-123');
    });

    it('strips trailing query params', () => {
      expect(extractNodeIdFromHref('nodespace://abc-123?hierarchy=true')).toBe('abc-123');
      expect(extractNodeIdFromHref('nodespace://node/abc-123?deleted=true')).toBe('abc-123');
    });

    it('returns null for non-nodespace hrefs', () => {
      expect(extractNodeIdFromHref('https://example.com')).toBeNull();
      expect(extractNodeIdFromHref('/relative')).toBeNull();
      expect(extractNodeIdFromHref('')).toBeNull();
    });

    it('returns null when the id is empty', () => {
      expect(extractNodeIdFromHref('nodespace://')).toBeNull();
      expect(extractNodeIdFromHref('nodespace://node/')).toBeNull();
      expect(extractNodeIdFromHref('nodespace://?deleted=true')).toBeNull();
    });
  });
});

describe('External Links Utility - openUrl', () => {
  let originalWindow: typeof globalThis.window;

  beforeEach(() => {
    // Store original window
    originalWindow = globalThis.window;
    vi.clearAllMocks();
  });

  afterEach(() => {
    // Restore original window
    globalThis.window = originalWindow;
    vi.restoreAllMocks();
  });

  describe('URL validation', () => {
    it('throws error for URLs that are not http, https or mailto', async () => {
      await expect(openUrl('nodespace://abc')).rejects.toThrow('Invalid URL protocol');
      await expect(openUrl('file:///path')).rejects.toThrow('Invalid URL protocol');
      await expect(openUrl('tel:+15550100')).rejects.toThrow('Invalid URL protocol');
      await expect(openUrl('/relative/path')).rejects.toThrow('Invalid URL protocol');
      await expect(openUrl('not-a-url')).rejects.toThrow('Invalid URL protocol');
    });

    it('accepts mailto URLs', async () => {
      const mockOpen = vi.fn();
      globalThis.window = {
        open: mockOpen,
      } as unknown as typeof globalThis.window;

      await openUrl('mailto:user@example.com');
      expect(mockOpen).toHaveBeenCalledWith('mailto:user@example.com', '_blank', 'noopener,noreferrer');
    });

    it('accepts http URLs', async () => {
      // Mock window.open for browser mode
      const mockOpen = vi.fn();
      globalThis.window = {
        open: mockOpen,
      } as unknown as typeof globalThis.window;

      await openUrl('http://example.com');
      expect(mockOpen).toHaveBeenCalled();
    });

    it('accepts https URLs', async () => {
      // Mock window.open for browser mode
      const mockOpen = vi.fn();
      globalThis.window = {
        open: mockOpen,
      } as unknown as typeof globalThis.window;

      await openUrl('https://example.com');
      expect(mockOpen).toHaveBeenCalled();
    });
  });

  describe('Browser mode (non-Tauri)', () => {
    beforeEach(() => {
      // Simulate browser environment (no Tauri)
      const mockOpen = vi.fn();
      globalThis.window = {
        open: mockOpen,
      } as unknown as typeof globalThis.window;
    });

    it('opens URL in new browser tab', async () => {
      const mockOpen = vi.fn();
      globalThis.window = {
        open: mockOpen,
      } as unknown as typeof globalThis.window;

      await openUrl('https://example.com');

      expect(mockOpen).toHaveBeenCalledWith(
        'https://example.com',
        '_blank',
        'noopener,noreferrer'
      );
    });

    it('opens URL with security options', async () => {
      const mockOpen = vi.fn();
      globalThis.window = {
        open: mockOpen,
      } as unknown as typeof globalThis.window;

      await openUrl('https://example.com/path?query=value');

      // Should use noopener,noreferrer for security
      expect(mockOpen).toHaveBeenCalledWith(
        'https://example.com/path?query=value',
        '_blank',
        'noopener,noreferrer'
      );
    });
  });

  describe('Tauri mode', () => {
    beforeEach(() => {
      // Simulate Tauri environment
      tauriOpenUrl.mockReset();
      tauriOpenUrl.mockResolvedValue(undefined);
      globalThis.window = {
        __TAURI_INTERNALS__: {},
        open: vi.fn()
      } as unknown as typeof globalThis.window;
    });

    it('hands the URL to the Tauri opener plugin and not to window.open', async () => {
      const mockOpen = vi.fn();
      globalThis.window = {
        __TAURI_INTERNALS__: {},
        open: mockOpen
      } as unknown as typeof globalThis.window;

      await openUrl('https://example.com/page');

      expect(tauriOpenUrl).toHaveBeenCalledTimes(1);
      expect(tauriOpenUrl).toHaveBeenCalledWith('https://example.com/page');
      expect(mockOpen).not.toHaveBeenCalled();
    });

    it('opens a mailto link through the Tauri opener plugin', async () => {
      await openUrl('mailto:someone@example.com');

      expect(tauriOpenUrl).toHaveBeenCalledWith('mailto:someone@example.com');
    });

    it('rejects an invalid protocol without calling the opener plugin', async () => {
      await expect(openUrl('file:///etc/passwd')).rejects.toThrow('Invalid URL protocol');

      expect(tauriOpenUrl).not.toHaveBeenCalled();
    });

    it('propagates a failure of the opener plugin to the caller', async () => {
      tauriOpenUrl.mockRejectedValueOnce(new Error('opener failed'));

      await expect(openUrl('https://example.com')).rejects.toThrow('opener failed');
    });
  });
});

describe('External Links Utility - strict parsing of links from outside the app', () => {
  const id = '123e4567-e89b-42d3-a456-426614174000';

  it('accepts the canonical and legacy forms', () => {
    expect(parseExternalNodespaceUrl(`nodespace://${id}`)).toBe(id);
    expect(parseExternalNodespaceUrl(`nodespace://node/${id}`)).toBe(id);
    expect(parseExternalNodespaceUrl(`nodespace://${id}/`)).toBe(id);
    expect(parseExternalNodespaceUrl(`NodeSpace://${id.toUpperCase()}`)).toBe(id);
    expect(parseExternalNodespaceUrl('nodespace://2026-12-07')).toBe('2026-12-07');
  });

  it('ignores a query string and never returns it', () => {
    expect(parseExternalNodespaceUrl(`nodespace://${id}?hierarchy=true`)).toBe(id);
    expect(parseExternalNodespaceUrl(`nodespace://${id}?delete=1&x=%00`)).toBe(id);
    expect(parseExternalNodespaceUrl('nodespace://?x=' + id)).toBeNull();
  });

  it.each([
    ['empty', ''],
    ['other scheme', `https://${id}`],
    ['no scheme', id],
    ['no id', 'nodespace://'],
    ['not an id', 'nodespace://create'],
    ['short id', 'nodespace://123e4567'],
    ['userinfo', `nodespace://user@${id}`],
    ['port', `nodespace://${id}:80`],
    ['extra path', `nodespace://${id}/edit`],
    ['legacy form with extra path', `nodespace://node/${id}/x`],
    ['double slash', `nodespace://${id}//`],
    ['fragment', `nodespace://${id}#x`],
    ['fragment after a query', `nodespace://${id}?x#y`],
    ['empty fragment after a query', `nodespace://${id}?x=1#`],
    ['percent encoding', `nodespace://%31${id.slice(1)}`],
    ['whitespace', `nodespace:// ${id}`],
    ['control character', `nodespace://${id}\n`],
    ['backslash', `nodespace://node\\${id}`],
    ['impossible date', 'nodespace://2026-02-30'],
    ['over long', `nodespace://${id}?${'a'.repeat(300)}`]
  ])('rejects %s', (_name, link) => {
    expect(parseExternalNodespaceUrl(link)).toBeNull();
  });
});
