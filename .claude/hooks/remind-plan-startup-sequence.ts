#!/usr/bin/env bun
/**
 * PreToolUse hook: reminds the agent that a plan carries the startup steps and
 * the final steps of the issue workflow.
 *
 * Fires before EnterPlanMode. Prints a reminder to stderr so Claude Code
 * surfaces it as a message. Context clears between planning and
 * implementation, so the implementing agent sees only the plan; the steps
 * themselves live in the skill "Working an Issue in nodespace-core" (STEP 10)
 * and are not repeated here.
 *
 * Exits 0 always (non-blocking).
 */

process.stderr.write(`
⚠️  PLAN MODE REMINDER: the plan MUST carry the startup steps as its step 0 and
the final steps (STEP 13 to STEP 18) at its end, with the standards the
implementer needs inline: the implementing agent will only see the plan, not
this conversation.

Read the skill "Working an Issue in nodespace-core" and follow its STEP 10:
  nodespace skill get "Working an Issue in nodespace-core"
`);

process.exit(0);
