#!/usr/bin/env bun
/**
 * Writes `packages/skill/SKILL.md` to a destination with the minimum CLI
 * version (the workspace version), shared front matter, and `skill_digest`
 * stamped in, for packaging steps that copy the skill outside `build-skill.ts`
 * -- the release tarball of the skill-installer resources.
 * Usage: `bun run scripts/stamp-skill-md.ts <dest>`.
 */
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { stampMinCliVersion, workspaceVersion } from "../packages/skill/src/min-cli-version";
import { buildSkillMd } from "../packages/skill/src/skill-digest";

const REPO_ROOT = join(import.meta.dir, "..");

export function stampedSkillMd(repoRoot: string = REPO_ROOT): string {
  const stamped = stampMinCliVersion(
    readFileSync(join(repoRoot, "packages", "skill", "SKILL.md"), "utf8"),
    workspaceVersion(repoRoot),
  );
  return buildSkillMd(stamped);
}

if (import.meta.main) {
  const dest = process.argv[2];
  if (!dest) {
    console.error("usage: stamp-skill-md.ts <dest>");
    process.exit(2);
  }
  mkdirSync(dirname(resolve(dest)), { recursive: true });
  writeFileSync(dest, stampedSkillMd());
}
