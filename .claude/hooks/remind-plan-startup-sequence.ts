#!/usr/bin/env bun
/**
 * PreToolUse hook: reminds the agent to embed the startup sequence and the
 * final steps in any plan.
 *
 * Fires before EnterPlanMode. Prints a reminder to stderr so Claude Code
 * surfaces it as a message — ensuring the agent includes the startup sequence
 * as Step 0 and the final steps at the end of the plan it is about to write.
 *
 * Exits 0 always (non-blocking).
 */

process.stderr.write(`
⚠️  PLAN MODE REMINDER: Your plan MUST include the startup sequence as Step 0
and the final steps at its end.

Because context clears between planning and implementation, the implementing
agent will ONLY see the plan, not this conversation.

Include this as Step 0 in your plan:
  Step 0: Complete startup sequence
    - git status (commit any pending changes), on the primary checkout
    - git fetch origin && git pull origin main
    - bun run worktree issue-<N>-brief-desc  (creates .worktrees/<name> on worktree-<name> and installs;
      a Claude Code session then enters it with EnterWorktree({path: "<printed path>"}))
    - bun run test  →  record baseline
    - claim the task in NodeSpace (start it with the version you read)

Also include at the end of the plan:
  Final steps:
    - bun run test:changed
    - bun run quality:fix, then commit
    - git push origin HEAD:issue-<N>-brief-desc  (lint only)
    - gh pr create --head issue-<N>-brief-desc
    - after the user approves the merge: bun run merge <PR#>,
      then bun run worktree remove issue-<N>-brief-desc from the primary checkout

Inline the standards the implementing agent needs as well.

Detail: AGENTS.md, "Mandatory Startup Sequence", and the skill "Working an Issue in nodespace-core" (STEP 10).
`);

process.exit(0);
