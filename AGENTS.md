# NodeSpace Development Agent Guide

This guide holds what an agent needs to start and the rules the NodeSpace standards do not hold. The standards are skills in the NodeSpace workspace, attached to the `nodespace-core` project (`54751b77-462a-44e9-af89-409245df92d9`): **"NodeSpace Core standards"** is the entry point and names the skill or page to read for each kind of work, on top of **"NodeSpace engineering standards"**. Read one with `nodespace skill get <id>` when a link or `nodespace skill list` gives its id (by its exact title, `nodespace skill get "<title>"`, only when you have no id), find the one that applies with `nodespace skill find "<what you are about to do>"`, and reach a design page or decision with `nodespace search "<title>"` then `nodespace node get <id>`. Where this guide and a standard differ, the standard wins, except for "Merging" below, which only this guide holds.

## Mandatory Startup Sequence

**Before any task, read the skill "Working an Issue in nodespace-core" and follow it step by step**, including its sequence for resuming from a WIP handoff commit. Every agent, in any harness, creates its issue worktree with `bun run worktree <name>`, which makes `.worktrees/<name>` on branch `worktree-<name>`, installs it and prints its path, and removes it after the merge with `bun run worktree remove <name>`. The team's work is tracked in NodeSpace, not in GitHub issues ("NodeSpace engineering standards").

## CRITICAL: Existing Data Is Kept - The Upgrade Runner Is the Only Migration

The team works in a live NodeSpace workspace: never assume a database can be reset (a scratch database you created is yours to recreate). The upgrade runner (`packages/core/src/db/upgrade/`) is the only place that carries data from an older built-in shape: a daemon runs it before it opens a database, and its numbered steps, one per shape level, each tied to its change-log entry, are the only code that moves existing rows. Write no other data migration, backfill, lazy on-read format upgrade, compatibility shim, `#[deprecated]`, dual-mode support, feature flag for compatibility, second version of an API, or transition or soak period (unless coordinating across active worktrees): no running code reads two shapes, so implement the new shape directly and delete the old code. A change existing data does not take up by itself is classified `migrate` in the shape record's change log and gets its upgrade step; if you are unsure whether it needs one, say so on the work item and ask. The full rule is in "NodeSpace engineering standards" ("Existing data is kept"), the page "Changing a Core Node Type" ("No compatibility code") and the spec "Automatic upgrade of a local database".

`packages/core/src/db/schema.rs` is the SQL schema bootstrap (DDL), not a data migration, and stays: `create_schema` defines the current shape directly for a fresh database. A database records its shape level in a meta row outside the compared shape (`packages/core/src/db/shape_level.rs`), and that stored level is the only version on disk. When the shape changes, edit that DDL; never add a `user_version` check or a versioned step outside the upgrade runner.

## Sync Boundary (CRITICAL)

Core holds no Sync code, Sync state or edition branching, and the word "Pro" is not used; Sync work and fixes are built in nodespace-sync, and core gains only generic extension points. Read the decision "Core is complete and ships no Sync code" before any sync-boundary work.

## Node Types (CRITICAL)

Any change to a node type, field, relationship, structural rule or subtype, even one enum value, follows the page "Changing a Core Node Type" (and the page "Adding a Core Node Type by Kind" for a new type). They are pages, not skills: read them with `nodespace node get 764ed78e-9ff0-431e-b3b3-12c04834907a` and `nodespace node get 0f9ec3c5-98bf-4c8c-818f-2b8983124c38`.

## Sub-Agent Commissioning

When commissioning a specialized sub-agent, you MUST include these instructions verbatim. The review agent of the review loop is the one exception: it is told only to follow "Reviewing a Pull Request in nodespace-core", which has it record findings on the issue, comment on the pull request and set the issue's status.

```
IMPORTANT SUB-AGENT INSTRUCTIONS:
- DO NOT repeat the startup sequence (git status, branch creation, claiming the task, etc.) - the main agent has already completed this
- You are working on an EXISTING feature branch with the task already claimed and in progress
- Focus ONLY on the specific technical implementation task assigned to you
- DO NOT commit changes or create pull requests - the main agent will handle all git operations and PR creation
- DO NOT update the task's status or open or comment on pull requests - the main agent manages project status
- Follow all project standards (no lint suppression, use Bun only, etc.) but skip the administrative steps
- Continue with the existing implementation approach and maintain consistency with established patterns
- Return control to main agent when your technical work is complete
```

## Merging

**Merging:** the user has approved merging once the review loop ends with no re-review needed on the latest commit: a fresh review agent follows the skill "Reviewing a Pull Request in nodespace-core", and the implementer follows "Addressing Review Findings in nodespace-core" after every review (STEP 16 of "Working an Issue in nodespace-core"). A documentation-only change, a graph-only edit and a small code change as STEP 16 defines them are exempt from the review loop and merge on the gate alone; the pull request body names the exemption. A documentation-only Markdown change is committed and pushed to `main` directly, with no worktree or pull request. Then the agent that owns the pull request runs `bun run merge <PR#>` itself, and does its own cleanup after it lands. Each review step runs in the same turn as the one before it: when the addressing skill decides a re-review is needed, the agent starts a fresh review agent itself and does not wait to be asked. If a re-review is needed, a finding needs the user's decision, or the user has said to hold, the agent stops and says so. A spec or decision to approve, a deletion in the workspace and any other real decision stay with the user. Before merging, the agent files the follow-ups that are real, scoped and not already covered, and skips nits and duplicates (the skill "Handling Scope Found While Implementing").

## WIP Handoff Commits

Only for an intentional session handoff (work spanning sessions, near the context limit, before a risky change), never for normal development. Push it at once (`--no-verify` is allowed for it), then record a handoff summary and the commit link on the task in NodeSpace. The message starts `WIP: <what was done>` and has these sections: `## Completed in This Session`, `## Remaining Work` (as `- [ ]` items), `## Current State` (files modified, tests status, known issues, dependencies), `## Context for Next Session` (2-3 sentences: approach, key decisions, next focus) and `## Acceptance Criteria Status` (the task's criteria, checked or not).
