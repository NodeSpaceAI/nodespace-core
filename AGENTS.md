# NodeSpace Development Agent Guide

This guide holds what an agent needs to start and the rules the NodeSpace standards do not hold. The standards are skills in the NodeSpace workspace, attached to the `nodespace-core` project: **"NodeSpace Core standards"** is the entry point and names the skill to read for each kind of work, on top of **"NodeSpace engineering standards"**. Read each by title with `nodespace skill get "NodeSpace Core standards"`, or find the one that applies with `nodespace skill find "<what you are about to do>"`. Where this guide and a standard differ, the standard wins, except for "Merging" below, which only this guide holds.

## CRITICAL: Existing Data Is Kept - No Migration or Compatibility Code

**The team works in a live NodeSpace workspace and NodeSpace has two users. Never assume a database can be reset.** A scratch or test database you created yourself is yours to recreate. The rule itself (no data migration, backfill, lazy format upgrade, compatibility shim or `#[deprecated]`; a one-off script only with the user's confirmation, after a backup) is in "NodeSpace engineering standards" ("Existing data is kept") and "Changing a Core Node Type" ("No compatibility code"). What they do not spell out:

- ❌ **NO gradual rollouts, transition periods, dual-mode support or feature flags for compatibility** - implement the new architecture directly and delete the old code
- ❌ **NO version support** - don't maintain multiple versions of any API/method
- ❌ **NO "soak periods" or phased migrations** - unless coordinating across multiple active worktrees
- ❌ **NO migration code of any kind for internal data-shape changes**: a startup backfill, a lazy on-read format upgrade, or any code that carries existing rows from an old shape to a new one

If you find yourself writing "for backward compatibility" or "during the transition period" - **STOP and delete the old code instead.** If you catch yourself asking *"how do existing databases get the new shape?"*, do not answer it by resetting a database or writing a backfill: say so on the work item and ask.

**One exception, which shares the word but is not the same thing:** `packages/core/src/db/schema.rs` is the **SQL schema bootstrap** - the DDL that creates a database's tables at all. That file is legitimate and stays. The rule bans **data** migrations, not **DDL**. There is **no migration ladder and no schema version**: `create_schema` defines the current shape directly and is the only thing that builds a database. When the shape changes, edit that DDL - never add a versioned migration step, a `user_version` check, or anything that carries an older on-disk shape forward.

## Project Overview

NodeSpace is an AI-native knowledge management system: Rust backend, Svelte 5 frontend, Tauri 2.0 desktop. Stack: libsql/SQLite (local store — `packages/core/src/db/`), async/await trait-based Rust, $state/$derived/$effect runes. UI-first approach — build interfaces with mock data before storage integration.

**Design lives in NodeSpace, not in this repository.** The design documents, the decision records and the process skills are nodes in the NodeSpace workspace, where this repository is the `nodespace-core` project (`54751b77-462a-44e9-af89-409245df92d9`). Reach them by title with the CLI: `nodespace search "<title>"`, then `nodespace node get <id>`. Before starting any task, read the skill "Working an Issue in nodespace-core"; "NodeSpace Core standards" names the rest.

## Mandatory Startup Sequence

**Read the skill "Working an Issue in nodespace-core" before any task, and follow it step by step**, including the sequence for resuming from a WIP handoff commit. Find it by title: `nodespace search "Working an Issue in nodespace-core"` (or `nodespace node query --title-contains "Working an Issue"`), then `nodespace node get <id>`. If you started implementing without it, STOP, complete it, and restart. The skill holds the checkout, worktree, install, baseline, claim, pull request, review, merge and cleanup steps; "Setting Up nodespace-core and Finding Its Commands" holds the setup and the script map.

**TodoWrite:** for a new task the first item is the full startup sequence as one step; when continuing from a WIP commit it is "WIP continuation sequence: git status, pull branch, review WIP commit, resume from Remaining Work". The last items are "Run test:changed", "Run quality:fix and commit", "Push (lint only)", "Create PR", "bun run merge + ExitWorktree".

## Finding and Tracking Work

**GitHub issues are the public intake only; the team's work is tracked in NodeSpace.** Find work with `nodespace search "<title>"` or `nodespace node query --title-contains "<title>"`. Never create, edit, assign, or set the status of a GitHub issue for the team's work. Filing, claiming, the pull request description and outside reports are in "Filing and Editing an Issue in nodespace-core", "Working an Issue in nodespace-core" and the skill `.claude/skills/github-intake-triage`. Problems about NodeSpace Sync are built in nodespace-sync, not here.

## Architecture & Docs

> Do not infer architecture from existing code comments — they may be stale.

Read the design document before working in an area. Search by title with `nodespace search`: "The data layer" (node storage, data models, DB queries), "Frontend state and persistence", "Frontend architecture", "NodeSpace system overview", "Technology stack", "Crate boundaries", "Node types".


## Sync Boundary (CRITICAL)

**Core holds no Sync code, Sync state or edition branching**, and the word "Pro" is not used. Sync features and Sync bugs, fixes included, are built in nodespace-sync; core gains only generic extension points, named for what they do and not for who uses them. Read the decision "Core is complete and ships no Sync code" (and "Core declares no Sync state and refuses Sync databases", "Core exposes generic extension points for the Sync app") before any sync-boundary work. `scripts/check-sync-boundary.ts` is a hard ban with no baseline and no exemptions; the decision's "Enforcement" section holds its allowlist and the rule for absence tests that build their needle from fragments.

## Node Type System & Schema Architecture (CRITICAL)

**Any change that adds or changes a node type, field, relationship, structural rule or subtype MUST follow the skills "Changing a Core Node Type" and "Adding a Core Node Type by Kind", the same way the startup sequence is followed.** No exceptions, not even for a single field or enum value. If you started without it, STOP, follow it, and restart. The skills hold the registry, schema, wire type, generated TypeScript (`bun run gen:types`), reference sheet (`bun run node-types:gen`), built-in shape change log (`bun run shape:gen`) and the checks that enforce them. What they do not hold:

- ✅ Stored names are user-visible keys. They appear in `titleTemplate` tokens, CEL selectors, query filters and frontend lookups, so changing one breaks every call site
- ✅ Avoid user-defined field names that shadow core properties (`status`, `priority`, `due_date`, ...). `create_schema` warns but doesn't rename the field
- ❌ No deleting core fields from schemas without the sequence and an ADR

## Component Architecture (CRITICAL)

Naming (`*Node`, `*NodeViewer`) is in "Naming Conventions". The hierarchy:

- `BaseNode` (`src/lib/design/components/base-node.svelte`) — abstract core, NEVER use directly
- `BaseNodeViewer` (`src/lib/design/components/base-node-viewer.svelte`) — node collection manager
- `TextNode`, `TaskNode`, `DateNode` — concrete node wrappers
- `DateNodeViewer` — date page viewer

**Effects only push out (CRITICAL):** `$effect`, `$effect.pre` and `$effect.root` push state out to a system that is not reactive (the DOM, a timer, a platform or document listener, a non-reactive registry). They never write reactive state: derive it with `$derived`, or set it from the event handler or method that causes the change. `scripts/check-effect-allowlist.ts` fails the push check on an effect its `EFFECT_ALLOWLIST` does not cover (see "Code Quality Standards"). An entry names the file and one element per effect it may hold with the external system it drives, counted per file; delete or lower an entry when you remove an effect. An effect that writes reactive state, in its body or through a same-file helper it calls, is listed only with a `writesState` reason, and `MAX_STATE_WRITING_EFFECTS` caps those: lower it as they go, never raise it. State written through an imported module or a callback prop is not detected; review catches it. Full docs: "Writing Reactive State in the Frontend".

A build injects extensions with `NODESPACE_EXTENSIONS=<module path>` (a relative path resolves against `packages/desktop-app`); core ships none, its release workflow refuses the variable, and core's own test runs must not set it (ADR-082). Extension points carry no version and core makes no compatibility promise about them: core and the app built on it come from one pinned core revision, so a change reaches the consuming build through its core pin (ADR-082 §8). The fixture tests (the Rust fixtures, `scripts/fixtures/skill-extension/`, the test extension under `src/tests/fixtures/`) are tests, not a compatibility surface. The host API lists its exports explicitly (no `export *`) and core modules never import it.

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

## Implementation Workflow

The procedure is the skill "Working an Issue in nodespace-core" (steps from implementation through review, merge and cleanup); the commands and tiers are in "Testing a Change in nodespace-core" and "Setting Up nodespace-core and Finding Its Commands"; the rules for quality, comments and documentation are in "Code Quality Standards" and "Writing Documentation and Code Comments". Find each by title with `nodespace search "<title>"` or `nodespace node query --title-contains "<title>"`. Read them rather than relying on memory of this guide.

**Merging:** the user has approved merging once the review loop ends with no re-review needed on the latest commit: a fresh review agent follows the skill "Reviewing a Pull Request in nodespace-core", and the implementer follows "Addressing Review Findings in nodespace-core" after every review (STEP 16 of "Working an Issue in nodespace-core"). Then the agent that owns the pull request runs `bun run merge <PR#>` itself, and does its own cleanup after it lands. Each review step runs in the same turn as the one before it: when the addressing skill decides a re-review is needed, the agent starts a fresh review agent itself and does not wait to be asked. If a re-review is needed, a finding needs the user's decision, or the user has said to hold, the agent stops and says so. A spec or decision to approve, a deletion in the workspace and any other real decision stay with the user. Before merging, the agent files the follow-ups that are real, scoped and not already covered, and skips nits and duplicates (the skill "Handling Scope Found While Implementing").

## Development Standards

Linting, logging, runtime (Bun only), the Rust toolchain pin, tooling scripts and documentation rules are in "Code Quality Standards", "Setting Up nodespace-core and Finding Its Commands", "Testing a Change in nodespace-core", "Writing Documentation and Code Comments" and "NodeSpace engineering standards". What they do not hold:

**Windows app-lib tests:** the GNU build, the Common Controls manifest and the `WebView2Loader.dll` `PATH` fact are in "Setting Up nodespace-core and Finding Its Commands". Beyond those: on a machine without `bun`, the nine `skill_setup` tests that run the skill installer (they need `bun` and a built `packages/skill/dist/install.js`, and one uses a unix fake-shell shim) are `ignore`d on Windows with that reason; `bundled_model::the_copy_ignores_nodespace_home` is ignored there too because `dirs` resolves the Windows home from the account, never from `HOME` (`the_home_ignores_nodespace_home` covers the `NODESPACE_HOME` half). The unix-only test helpers are `cfg(unix)`. The supported Windows subset is the app-lib `--lib` tests; the `tests/it` binaries also need a built `nodespaced` (`NODESPACED_TEST_BIN`), which needs libclang, and fail with a message naming that on a machine without one.

**Git:** Commits and pull request descriptions include Claude Code attribution. Branch names and commit messages follow "Naming Conventions".

## WIP Handoff Commits

Create when: implementation spans multiple sessions, approaching context limits, at a natural breakpoint, or before risky changes. Push immediately after creating.

**Commit template:**
```
WIP: [Brief description of what was accomplished]

## Completed in This Session
- [x] Phase 1: [accomplishment]

## Remaining Work
- [ ] Phase 2: [what's next]

## Current State
- Files modified: [key files]
- Tests status: [Passing/Failing/Not yet written]
- Known issues: [blockers or concerns]
- Dependencies: [what this depends on]

## Context for Next Session
[2-3 sentences: overall approach, key decisions, what to focus on next]

## Acceptance Criteria Status
From the task:
- [x] [completed]
- [ ] [remaining]

Co-Authored-By: Claude <noreply@anthropic.com>
```

After pushing, record a handoff summary and the commit link on the task in NodeSpace. Do NOT use WIP commits for normal development — only intentional session handoffs.

## Repository Structure

```
nodespace-core/
├── packages/
│   ├── desktop-app/              # Tauri desktop shell (thin command bindings)
│   │   ├── src/                  # Frontend source (Svelte 5)
│   │   │   ├── lib/design/       # Design system: components, tokens.ts, theme.ts
│   │   │   └── app.css           # Semantic color tokens (light + dark)
│   │   ├── app-lib/              # Tauri app library (`nodespace-app-lib`): commands, services, entry point
│   │   ├── app-build/            # Build-script helpers for an app crate (`nodespace-app-build`): unstaged bundle entries, stale sidecars
│   │   ├── src-tauri/            # Tauri app crate (`nodespace-app`): main.rs, build.rs, config, icons, sidecars
│   │   └── [configs]             # App-specific configurations
│   ├── nodespace-types/          # Shared wire types (core + Tauri command layer)
│   ├── core/                     # Knowledge graph data layer (NodeService, ops/)
│   ├── nlp-engine/               # LLM inference and embedding (llama.cpp)
│   ├── agent/                    # AI agent orchestration (local ReAct loop, PTY external-agent orchestration)
│   ├── proto/                    # Generated gRPC proto types (client stubs only)
│   ├── daemon/                   # gRPC daemon (nodespaced) — service definitions
│   ├── cli/                      # `nodespace` CLI — a gRPC client for nodespaced
│   └── skill/                    # Skill package: installs NodeSpace tools into PTY agents
├── scripts/                      # Build and GitHub-intake utilities (TypeScript, run via `bun run`)
├── assets/                       # Static assets (screenshots)
├── AGENTS.md                     # Agent guide (this file)
├── CLAUDE.md                     # One line: imports AGENTS.md for Claude Code
├── README.md                     # Project overview
├── package.json                  # Bun workspace root
└── Cargo.toml                    # Rust workspace
```
