# NodeSpace Development Agent Guide

This guide holds what an agent needs to start and the rules the NodeSpace standards do not hold. The standards are skills in the NodeSpace workspace, attached to the `nodespace-core` project (`54751b77-462a-44e9-af89-409245df92d9`): **"NodeSpace Core standards"** is the entry point and names the skill or page to read for each kind of work, on top of **"NodeSpace engineering standards"**. Read one with `nodespace skill get "<title>"`, find the one that applies with `nodespace skill find "<what you are about to do>"`, and reach a design page or decision with `nodespace search "<title>"` then `nodespace node get <id>`. Where this guide and a standard differ, the standard wins, except for "Merging" below, which only this guide holds.

## Mandatory Startup Sequence

**Before any task, read the skill "Working an Issue in nodespace-core" and follow it step by step**, including its sequence for resuming from a WIP handoff commit. The team's work is tracked in NodeSpace, not in GitHub issues ("NodeSpace engineering standards").

## CRITICAL: Existing Data Is Kept - No Migration or Compatibility Code

The team works in a live NodeSpace workspace: never assume a database can be reset (a scratch database you created is yours to recreate). Write no data migration, backfill, lazy on-read format upgrade, compatibility shim, `#[deprecated]`, dual-mode support, feature flag for compatibility, second version of an API, or transition or soak period (unless coordinating across active worktrees): implement the new shape directly and delete the old code. If you catch yourself asking *"how do existing databases get the new shape?"*, do not answer it with a reset or a backfill: say so on the work item and ask. The full rule is in "NodeSpace engineering standards" ("Existing data is kept") and "Changing a Core Node Type" ("No compatibility code").

`packages/core/src/db/schema.rs` is the SQL schema bootstrap (DDL), not a data migration, and stays. There is no migration ladder and no schema version: `create_schema` defines the current shape directly. When the shape changes, edit that DDL; never add a versioned step, a `user_version` check, or anything that carries an older on-disk shape forward.

## Sync Boundary (CRITICAL)

Core holds no Sync code, Sync state or edition branching, and the word "Pro" is not used; Sync work and fixes are built in nodespace-sync, and core gains only generic extension points. Read the decision "Core is complete and ships no Sync code" before any sync-boundary work.

## Node Types (CRITICAL)

Any change to a node type, field, relationship, structural rule or subtype, even one enum value, follows "Changing a Core Node Type" (and "Adding a Core Node Type by Kind" for a new type). Beyond those:

- ✅ Stored names are user-visible keys. They appear in `titleTemplate` tokens, CEL selectors, query filters and frontend lookups, so changing one breaks every call site
- ✅ Avoid user-defined field names that shadow core properties (`status`, `priority`, `due_date`, ...). `create_schema` warns but doesn't rename the field
- ❌ No deleting core fields from schemas without the sequence and an ADR

## Areas Not Fully Held by the Standards

- **Architecture:** do not infer it from existing code comments, which may be stale; read the design page for the area ("The data layer", "Frontend state and persistence", "Frontend architecture", "NodeSpace system overview", "Technology stack", "Crate boundaries", "Node types").
- **Effects:** the rule is "Writing Reactive State in the Frontend"; the allowlist check is in "Code Quality Standards". An `EFFECT_ALLOWLIST` entry in `scripts/check-effect-allowlist.ts` names the file and one element per effect it may hold with the external system it drives, counted per file; an effect that writes reactive state is listed only with a `writesState` reason. Delete or lower an entry when you remove an effect.
- **Extensions:** "Extension points" holds the rules. In addition: a relative `NODESPACE_EXTENSIONS` path resolves against `packages/desktop-app`, and core's own test runs must not set it.
- **Windows app-lib tests** (the rest is in "Setting Up nodespace-core and Finding Its Commands"): on a machine without `bun`, the nine `skill_setup` tests that run the skill installer (they need `bun` and a built `packages/skill/dist/install.js`, and one uses a unix fake-shell shim) are `ignore`d on Windows with that reason; `bundled_model::the_copy_ignores_nodespace_home` is ignored there too because `dirs` resolves the Windows home from the account, never from `HOME` (`the_home_ignores_nodespace_home` covers the `NODESPACE_HOME` half). The unix-only test helpers are `cfg(unix)`. The supported Windows subset is the app-lib `--lib` tests; the `tests/it` binaries also need a built `nodespaced` (`NODESPACED_TEST_BIN`), which needs libclang, and fail with a message naming that on a machine without one.
- **Git:** pull request descriptions, like commits, include Claude Code attribution.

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

**Merging:** the user has approved merging once the review loop ends with no re-review needed on the latest commit: a fresh review agent follows the skill "Reviewing a Pull Request in nodespace-core", and the implementer follows "Addressing Review Findings in nodespace-core" after every review (STEP 16 of "Working an Issue in nodespace-core"). Then the agent that owns the pull request runs `bun run merge <PR#>` itself, and does its own cleanup after it lands. Each review step runs in the same turn as the one before it: when the addressing skill decides a re-review is needed, the agent starts a fresh review agent itself and does not wait to be asked. If a re-review is needed, a finding needs the user's decision, or the user has said to hold, the agent stops and says so. A spec or decision to approve, a deletion in the workspace and any other real decision stay with the user. Before merging, the agent files the follow-ups that are real, scoped and not already covered, and skips nits and duplicates (the skill "Handling Scope Found While Implementing").

## WIP Handoff Commits

Only for an intentional session handoff (work spanning sessions, near the context limit, before a risky change), never for normal development. Push it at once (`--no-verify` is allowed for it), then record a handoff summary and the commit link on the task in NodeSpace. The message starts `WIP: <what was done>` and has these sections: `## Completed in This Session`, `## Remaining Work` (as `- [ ]` items), `## Current State` (files modified, tests status, known issues, dependencies), `## Context for Next Session` (2-3 sentences: approach, key decisions, next focus) and `## Acceptance Criteria Status` (the task's criteria, checked or not), and ends with the attribution line.
