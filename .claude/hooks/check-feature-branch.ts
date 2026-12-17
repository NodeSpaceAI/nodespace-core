#!/usr/bin/env bun
/**
 * PreToolUse hook: points the agent to the startup sequence when it edits
 * files on the `main` branch.
 *
 * Issue work happens in an isolated worktree, whose branch is never `main`, so
 * the hook is silent there. On `main` it points to the skill that holds the
 * startup sequence, because being on `main` often means the sequence was
 * skipped; the steps themselves live in that skill and are not repeated here.
 * Not every edit on `main` is issue work (a documentation-only Markdown change
 * is committed there directly), so the reminder does not block.
 *
 * Exits 0 in all cases (never blocks). The reminder goes to stderr so Claude
 * Code surfaces it as a message to the agent.
 */

import { execSync } from 'child_process';

function getCurrentBranch(): string {
  try {
    return execSync('git branch --show-current', { encoding: 'utf8' }).trim();
  } catch {
    // Not a git repo or git not available — allow through
    return '';
  }
}

const branch = getCurrentBranch();

if (branch === 'main') {
  process.stderr.write(`
⚠️  REMINDER: You are editing on the \`main\` branch of the primary checkout.

Work on an issue belongs in an isolated worktree. If this edit is issue work,
stop and follow the skill "Working an Issue in a NodeSpace Repository" from step 1,
with the core commands in "NodeSpace Core standards"
(\`nodespace skill get "Working an Issue in a NodeSpace Repository"\`), then make the edit
inside the worktree it creates. If it is not issue work, ignore this reminder.
`);
}

process.exit(0);
