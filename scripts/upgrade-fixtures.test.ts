import { describe, expect, it } from 'bun:test';
import {
  assetTarget,
  idFrom,
  supportedReleases,
  versionFrom,
  withFixture,
  writtenIdFrom,
  type Fixture
} from './upgrade-fixtures';

const release = (name: string, level: number) => ({ name, level, floor: 0, hash: 'h' });

describe('supportedReleases', () => {
  it('keeps the releases from the floor to the build level', () => {
    const releases = [release('0.3.15', 1), release('0.3.16', 2), release('0.3.17', 2), release('0.3.18', 3)];
    expect(supportedReleases(releases, { level: 3, floor: 2 }).map((r) => r.name)).toEqual([
      '0.3.16',
      '0.3.17',
      '0.3.18'
    ]);
    expect(supportedReleases(releases, { level: 2, floor: 2 }).map((r) => r.name)).toEqual([
      '0.3.16',
      '0.3.17'
    ]);
  });
});

describe('assetTarget', () => {
  it('names the published binaries for this machine', () => {
    expect(assetTarget('darwin', 'arm64')).toBe('aarch64-apple-darwin');
    expect(assetTarget('linux', 'x64')).toBe('x86_64-unknown-linux-gnu');
    expect(assetTarget('linux', 'arm64')).toBe('aarch64-unknown-linux-gnu');
  });

  it('refuses a machine no release publishes binaries for', () => {
    expect(() => assetTarget('darwin', 'x64')).toThrow('no release binaries');
  });
});

describe('reading the command line output', () => {
  const output = 'id:              5ab0-12\ntype:            text\nversion:         3\ncontent:\n    x\n';

  it('reads the id and version lines', () => {
    expect(idFrom(output)).toBe('5ab0-12');
    expect(versionFrom(output)).toBe(3);
  });

  it('fails on output with no id', () => {
    expect(() => idFrom('nothing here')).toThrow('no id');
  });

  it('reads the id a comment write made, not the node it is on', () => {
    const made = '0f4b3f94-1a2b-4c3d-8e4f-5a6b7c8d9e0f';
    const on = '9e0f5a6b-7c8d-4e4f-8c3d-1a2b0f4b3f94';
    expect(writtenIdFrom(`Added comment ${made} on node ${on} (version 1)\n`)).toBe(made);
    expect(writtenIdFrom(`Added reply ${made} to comment ${on}\n`)).toBe(made);
    expect(() => writtenIdFrom('nothing here')).toThrow('no id');
  });
});

describe('withFixture', () => {
  const fixture = (name: string, file = `${name}.sqlite.gz`): Fixture => ({
    release: name,
    level: 2,
    hash: 'h',
    file,
    nodes: [],
    editedSeed: { id: 's', nodeType: 'skill', content: 'c' },
    comments: []
  });

  it('replaces the same release and keeps release order', () => {
    const order = ['0.3.16', '0.3.17'];
    const merged = withFixture([fixture('0.3.17'), fixture('0.3.16', 'old')], fixture('0.3.16'), order);
    expect(merged.map((f) => [f.release, f.file])).toEqual([
      ['0.3.16', '0.3.16.sqlite.gz'],
      ['0.3.17', '0.3.17.sqlite.gz']
    ]);
  });
});
