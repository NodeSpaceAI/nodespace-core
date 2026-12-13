// Digest of a shipped `SKILL.md`, stored in its YAML front matter under
// `metadata.skill_digest`.
//
// `metadata` is one of the six top-level fields defined by the Agent Skills
// specification, so carrying `skill_digest` there keeps every installed and
// published copy spec-valid across all harnesses. The digest hashes the full
// file with that field removed, so any edit to the body or to another front
// matter field changes it, while stamping it is idempotent.

import { createHash } from 'node:crypto';
import { SHARED_SKILL_FRONTMATTER } from './agents.js';

/** Front matter key (under `metadata:`) that records the shipped skill digest. */
export const SKILL_DIGEST_FIELD = 'skill_digest';

interface FrontmatterParts {
  /** Lines between the opening and closing `---` delimiters (each ending with a newline). */
  fields: string;
  /** Everything after the closing `---` delimiter line. */
  afterClosing: string;
  /** Line ending used by the opening delimiter (`\n` or `\r\n`). */
  eol: string;
  /** Line ending after the closing `---` delimiter (`\n`, `\r\n`, or `''` at EOF). */
  closingEol: string;
}

/**
 * Splits leading YAML front matter (`---` ... `---`) from the rest of a
 * Markdown document. Returns `undefined` when the file does not open with a
 * closed front matter block (a horizontal rule `---` in the body never counts).
 */
function splitFrontmatter(markdown: string): FrontmatterParts | undefined {
  const open = /^---(\r?\n)/.exec(markdown);
  if (!open) return undefined;
  const eol = open[1]!;
  const bodyStart = open[0].length;

  let pos = bodyStart;
  while (pos <= markdown.length) {
    const lineEnd = markdown.indexOf('\n', pos);
    const rawEnd = lineEnd === -1 ? markdown.length : lineEnd;
    const hasCr = rawEnd > pos && markdown[rawEnd - 1] === '\r';
    const line = hasCr ? markdown.slice(pos, rawEnd - 1) : markdown.slice(pos, rawEnd);
    if (line === '---') {
      const closingEol = lineEnd === -1 ? '' : hasCr ? '\r\n' : '\n';
      const afterClosing = lineEnd === -1 ? '' : markdown.slice(lineEnd + 1);
      return {
        fields: markdown.slice(bodyStart, pos),
        afterClosing,
        eol,
        closingEol,
      };
    }
    if (lineEnd === -1) break;
    pos = lineEnd + 1;
  }
  return undefined;
}

/** Reassembles a document split by `splitFrontmatter`. */
function joinFrontmatter(parts: FrontmatterParts, lines: string[]): string {
  const fields = lines.length === 0 ? '' : `${lines.join(parts.eol)}${parts.eol}`;
  return `---${parts.eol}${fields}---${parts.closingEol}${parts.afterClosing}`;
}

/** Splits front matter `fields` into lines without their trailing line endings. */
function fieldLines(fields: string): string[] {
  if (fields === '') return [];
  const raw = fields.split(/\r?\n/);
  // `fields` ends with a line terminator when non-empty, leaving one empty trailing element.
  return raw[raw.length - 1] === '' ? raw.slice(0, -1) : raw;
}

interface MetadataBlock {
  /** Index of the `metadata:` top-level key line. */
  headerIndex: number;
  /** Exclusive end index of the indented block under `metadata:` (trailing blank lines excluded). */
  endIndex: number;
}

/** Locates the top-level `metadata:` mapping block inside front matter lines, if present. */
function findMetadataBlock(lines: string[]): MetadataBlock | undefined {
  const headerIndex = lines.findIndex(line => /^metadata:[ \t]*(?:#.*)?$/.test(line));
  if (headerIndex === -1) return undefined;

  let endIndex = headerIndex + 1;
  while (endIndex < lines.length) {
    const line = lines[endIndex]!;
    // Another top-level key ends the `metadata:` block.
    if (/^\S/.test(line) && !line.startsWith('#')) break;
    endIndex += 1;
  }
  while (endIndex > headerIndex + 1 && /^[ \t]*$/.test(lines[endIndex - 1]!)) {
    endIndex -= 1;
  }
  return { headerIndex, endIndex };
}

const DIGEST_LINE_RE =
  /^([ \t]+)skill_digest:[ \t]*(?:"([^"\r\n]*)"|'([^'\r\n]*)'|([^\s#\r\n]+))[ \t]*(?:#.*)?$/;

/** Whether `markdown` starts with a closed YAML front matter block. */
export function hasFrontmatter(markdown: string): boolean {
  return splitFrontmatter(markdown) !== undefined;
}

/**
 * Reads `metadata.skill_digest` from `markdown`'s YAML front matter, or
 * `undefined` when the file has no front matter or no `skill_digest` entry.
 */
export function readSkillDigest(markdown: string): string | undefined {
  const parts = splitFrontmatter(markdown);
  if (!parts) return undefined;

  const lines = fieldLines(parts.fields);
  const block = findMetadataBlock(lines);
  if (!block) return undefined;

  for (let i = block.headerIndex + 1; i < block.endIndex; i++) {
    const match = DIGEST_LINE_RE.exec(lines[i]!);
    if (match) {
      const value = match[2] ?? match[3] ?? match[4];
      return value === '' ? undefined : value;
    }
  }
  return undefined;
}

/**
 * Returns `markdown` with `metadata.skill_digest` removed from its front
 * matter. If `skill_digest` was the only entry under `metadata:`, the
 * `metadata:` header is removed too so stamping and stripping round-trip
 * cleanly. A document without front matter or without `skill_digest` is
 * returned unchanged.
 */
export function stripSkillDigest(markdown: string): string {
  const parts = splitFrontmatter(markdown);
  if (!parts) return markdown;

  const lines = fieldLines(parts.fields);
  const block = findMetadataBlock(lines);
  if (!block) return markdown;

  const remainingInBlock: string[] = [];
  let removedAny = false;
  for (let i = block.headerIndex + 1; i < block.endIndex; i++) {
    const line = lines[i]!;
    if (DIGEST_LINE_RE.test(line)) {
      removedAny = true;
    } else {
      remainingInBlock.push(line);
    }
  }
  if (!removedAny) return markdown;

  const hasOtherEntries = remainingInBlock.some(line => /^[ \t]+[^#\s]/.test(line));
  const updated = hasOtherEntries
    ? [...lines.slice(0, block.headerIndex + 1), ...remainingInBlock, ...lines.slice(block.endIndex)]
    : [...lines.slice(0, block.headerIndex), ...lines.slice(block.endIndex)];

  return joinFrontmatter(parts, updated);
}

/**
 * SHA-256 hex digest of `markdown` taken over everything except its
 * `metadata.skill_digest` front matter field.
 */
export function computeSkillDigest(markdown: string): string {
  return createHash('sha256').update(stripSkillDigest(markdown), 'utf8').digest('hex');
}

/**
 * Stamps `metadata.skill_digest` into `markdown`'s YAML front matter, hashed
 * over everything in `markdown` except that field. Throws when `markdown` has
 * no front matter block.
 */
export function stampSkillDigest(markdown: string): string {
  const stripped = stripSkillDigest(markdown);
  const parts = splitFrontmatter(stripped);
  if (!parts) {
    throw new Error('SKILL.md has no YAML front matter to stamp skill_digest into');
  }

  const digest = createHash('sha256').update(stripped, 'utf8').digest('hex');
  const lines = fieldLines(parts.fields);
  const block = findMetadataBlock(lines);

  let updated: string[];
  if (block) {
    let indent = '  ';
    for (let i = block.headerIndex + 1; i < block.endIndex; i++) {
      const m = /^([ \t]+)\S/.exec(lines[i]!);
      if (m) {
        indent = m[1]!;
        break;
      }
    }
    updated = [
      ...lines.slice(0, block.endIndex),
      `${indent}${SKILL_DIGEST_FIELD}: "${digest}"`,
      ...lines.slice(block.endIndex),
    ];
  } else {
    updated = [...lines, 'metadata:', `  ${SKILL_DIGEST_FIELD}: "${digest}"`];
  }

  return joinFrontmatter(parts, updated);
}

/**
 * Builds a complete `SKILL.md` with front matter and its `skill_digest`
 * stamped. Prepends `frontmatter` (defaulting to `SHARED_SKILL_FRONTMATTER`)
 * when `body` carries no front matter yet; leaves existing front matter intact
 * otherwise and updates its `skill_digest`.
 */
export function buildSkillMd(body: string, frontmatter: string = SHARED_SKILL_FRONTMATTER): string {
  const withFrontmatter = hasFrontmatter(body) ? body : `${frontmatter}\n${body}`;
  return stampSkillDigest(withFrontmatter);
}
