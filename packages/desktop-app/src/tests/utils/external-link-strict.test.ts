import { describe, it, expect } from 'vitest';
import { parseExternalNodespaceUrl } from '$lib/utils/external-links';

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
