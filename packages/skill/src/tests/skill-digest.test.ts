import { describe, it, expect } from 'vitest';
import { SHARED_SKILL_FRONTMATTER, buildSkillFrontmatter } from '../agents.js';
import {
  SKILL_DIGEST_FIELD,
  buildSkillMd,
  computeSkillDigest,
  hasFrontmatter,
  readSkillDigest,
  stampSkillDigest,
  stripSkillDigest,
} from '../skill-digest.js';

const SAMPLE_BODY = '# NodeSpace Skill\n\nUse `nodespace` to reach the graph.\n';
const SAMPLE_WITH_FM = `${SHARED_SKILL_FRONTMATTER}\n${SAMPLE_BODY}`;

describe('skill-digest', () => {
  describe('hasFrontmatter', () => {
    it('detects a closed YAML front matter block at the start of the file', () => {
      expect(hasFrontmatter(SAMPLE_WITH_FM)).toBe(true);
      expect(hasFrontmatter('---\r\nname: nodespace\r\n---\r\n# Body\r\n')).toBe(true);
    });

    it('rejects a plain body, even one containing horizontal rules', () => {
      expect(hasFrontmatter(SAMPLE_BODY)).toBe(false);
      expect(hasFrontmatter('# Title\n\n---\n\nname: fake\n\n---\n')).toBe(false);
      expect(hasFrontmatter('---\nname: unclosed\n')).toBe(false);
    });
  });

  describe('stampSkillDigest, readSkillDigest, stripSkillDigest and computeSkillDigest', () => {
    it('stamps a 64-hex SHA-256 digest under metadata and reads it back', () => {
      const stamped = stampSkillDigest(SAMPLE_WITH_FM);
      const digest = readSkillDigest(stamped);

      expect(digest).toMatch(/^[0-9a-f]{64}$/);
      expect(digest).toBe(computeSkillDigest(SAMPLE_WITH_FM));
      expect(digest).toBe(computeSkillDigest(stamped));
      expect(stamped).toContain(`metadata:\n  ${SKILL_DIGEST_FIELD}: "${digest}"\n---\n`);
    });

    it('round-trips through stripSkillDigest and is idempotent under repeated stamping', () => {
      const stamped = stampSkillDigest(SAMPLE_WITH_FM);

      expect(stripSkillDigest(stamped)).toBe(SAMPLE_WITH_FM);
      expect(stampSkillDigest(stamped)).toBe(stamped);
    });

    it('changes the digest when any byte of the body or front matter changes', () => {
      const base = computeSkillDigest(SAMPLE_WITH_FM);
      const bodyEdit = computeSkillDigest(`${SHARED_SKILL_FRONTMATTER}\n${SAMPLE_BODY} `);
      const fmEdit = computeSkillDigest(
        `${buildSkillFrontmatter({ compatibility: 'Targets NodeSpace app v0.3.17' })}\n${SAMPLE_BODY}`,
      );

      expect(bodyEdit).not.toBe(base);
      expect(fmEdit).not.toBe(base);
      expect(bodyEdit).not.toBe(fmEdit);
    });

    it('preserves other metadata entries when stamping and stripping', () => {
      const withMeta = '---\nname: nodespace\nmetadata:\n  author: nodespace\n---\n\n# Body\n';
      const stamped = stampSkillDigest(withMeta);
      const digest = readSkillDigest(stamped);

      expect(digest).toBe(computeSkillDigest(withMeta));
      expect(stamped).toContain('metadata:\n  author: nodespace\n  skill_digest:');
      expect(stripSkillDigest(stamped)).toBe(withMeta);
    });

    it('reads quoted and unquoted skill_digest values, and ignores body occurrences', () => {
      expect(
        readSkillDigest('---\nname: nodespace\nmetadata:\n  skill_digest: deadbeef\n---\n'),
      ).toBe('deadbeef');
      expect(
        readSkillDigest("---\nname: nodespace\nmetadata:\n  skill_digest: 'cafebabe'\n---\n"),
      ).toBe('cafebabe');
      expect(
        readSkillDigest('---\nname: nodespace\n---\nmetadata:\n  skill_digest: "in-body"\n'),
      ).toBeUndefined();
      expect(
        readSkillDigest('---\nname: nodespace\nother:\n  skill_digest: "wrong-section"\n---\n'),
      ).toBeUndefined();
    });

    it('replaces a stale skill_digest when re-stamped', () => {
      const stale = '---\nname: nodespace\nmetadata:\n  skill_digest: "0000"\n---\n\n# Body\n';
      const restamped = stampSkillDigest(stale);

      expect(readSkillDigest(restamped)).toBe(computeSkillDigest(stale));
      expect(readSkillDigest(restamped)).not.toBe('0000');
      expect(restamped.match(/skill_digest:/g)).toHaveLength(1);
    });

    it('throws when stamping a document with no front matter', () => {
      expect(() => stampSkillDigest(SAMPLE_BODY)).toThrow(/no YAML front matter/);
    });

    it('keeps top-level front matter keys strictly within the Agent Skills spec fields', () => {
      const SPEC_FIELDS = [
        'name',
        'description',
        'license',
        'compatibility',
        'metadata',
        'allowed-tools',
      ];
      const built = buildSkillMd(SAMPLE_BODY);
      const fm = /^---\n([\s\S]*?)\n---\n/.exec(built)?.[1] ?? '';
      const topLevelKeys = fm
        .split('\n')
        .filter(line => /^[A-Za-z][A-Za-z0-9_-]*:/.test(line))
        .map(line => line.slice(0, line.indexOf(':')));

      expect(topLevelKeys).toContain('metadata');
      for (const key of topLevelKeys) {
        expect(SPEC_FIELDS, `"${key}" is not a spec-defined front matter field`).toContain(key);
      }
    });
  });

  describe('buildSkillMd', () => {
    it('prepends front matter and stamps skill_digest onto a plain body', () => {
      const built = buildSkillMd(SAMPLE_BODY);
      expect(built.startsWith('---\nname: nodespace\n')).toBe(true);
      expect(built).toContain(SAMPLE_BODY);
      expect(readSkillDigest(built)).toBe(computeSkillDigest(built));
    });

    it('does not double front matter when called on an already-built SKILL.md', () => {
      const once = buildSkillMd(SAMPLE_BODY);
      const twice = buildSkillMd(once);
      expect(twice).toBe(once);
      expect(twice.match(/^---$/gm)).toHaveLength(2);
    });
  });
});
