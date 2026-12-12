#!/usr/bin/env bun
/**
 * Installs the prerequisites of `bun run build:windows:quick` that are
 * missing and skips those already present, reading the same list as the
 * build's preflight (scripts/windows-build-prereqs.ts). The build never
 * installs anything itself; running this command is the deliberate act, and an
 * agent runs it only with the user's confirmation.
 *
 * Usage:
 *   bun run setup:windows-build
 */

import { $ } from 'bun';
import { probePrerequisites } from './build-windows-quick';
import { PREREQUISITES, missingPrerequisiteList, type Prerequisite } from './windows-build-prereqs';

async function main(): Promise<void> {
  if (process.platform === 'win32') {
    console.error('error: setup:windows-build prepares a non-Windows host to cross-compile to Windows.');
    process.exit(1);
  }

  const facts = await probePrerequisites();
  const missing = missingPrerequisiteList(facts);
  const missingNames = new Set(missing.map((p) => p.name));
  for (const p of PREREQUISITES) {
    if (!missingNames.has(p.name)) console.log(`present: ${p.name}`);
  }
  if (missing.length === 0) {
    console.log('Nothing to install.');
    return;
  }

  const manual: Prerequisite[] = [];
  for (const p of missing) {
    if (!p.install) {
      manual.push(p);
      continue;
    }
    console.log(`\ninstalling ${p.name} (${p.reason}): ${p.install.join(' ')}`);
    await $`${p.install}`;
  }

  if (manual.length > 0) {
    for (const p of manual) console.error(`\nnot installed: ${p.name}. ${p.manualHint ?? ''}`);
    process.exit(1);
  }
  console.log('\nDone. Run `bun run build:windows:quick`.');
}

if (import.meta.main) {
  main().catch((err) => {
    console.error('\nsetup-windows-build failed:', err.message ?? err);
    process.exit(1);
  });
}
