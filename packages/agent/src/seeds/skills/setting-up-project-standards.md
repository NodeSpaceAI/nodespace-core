---
# Helps a user set up, attach, or update the standards skill(s) of a
# software project so procedures that expect project standards receive
# them when reading an issue of that project.
#
# Nothing is attached in advance: the user's project does not exist
# when NodeSpace is installed, and shipped text names no project,
# repository, or development tool.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c25
title: Setting Up Project Standards
use_for: >-
  Set up, attach, or change the standards of a software project: draft a short
  standards skill from the repository's guide and documents, offer to attach a
  shared standards skill already in the workspace, or update the standards
  already attached to the project.
tools:
  - search_nodes
  - get_related_nodes
  - get_node_context
  - search_skills
  - create_node
  - update_node
  - create_relationship
  - route_clarify
max_iterations: 16
# Separates it from Setting Up Agents and Repositories in the procedure
# lane on a request to link a repository checkout to its software project;
# the matrix holds it.
not_for: Link a repository or checkout to its software project, or set up coding agents.
applies_to:
  - software-project
  - skill
  - text
role: procedure
---
Use this when the user wants to set up, attach, or change the standards of a software project. A standards skill attached to a software project is handed over automatically whenever an issue of that project is read with its context, so procedures that expect project standards receive them. Connecting agents or linking a checkout to its project is covered by Setting Up Agents and Repositories.

APPROVAL BEFORE EVERY WRITE: create, change, and attach nothing until the user approves. Show the full draft (or the proposed edits to an existing standards skill) and every shared standards skill you offer to attach, name the project they will be attached to, and ask for the user's approval. <!-- include: standards-ask-first --> Wait for their yes before running any create, update, or attach step; if they ask for changes, revise the draft and ask again.

STEP 1, IDENTIFY THE SOFTWARE PROJECT: find the target software project in the workspace before reading or drafting anything. <!-- include: standards-find-project -->

STEP 2, CHECK WHAT STANDARDS ALREADY EXIST: inspect both the skills already attached to this project and any standards skills shared elsewhere in the workspace. <!-- include: standards-find-existing --> If this project already has a project-specific standards skill attached, you will update that skill in place instead of adding a second set. Note any shared standards skill already in the workspace (such as organization-wide or multi-project standards attached to other software projects) that is not yet attached to this project, so you can offer to attach it.

STEP 3, READ THE REPOSITORY'S GUIDE AND DOCUMENTS: gather the rules that hold for this repository from its own guide and documentation rather than inventing conventions. <!-- include: standards-read-repo -->

STEP 4, DRAFT THE STANDARDS SKILL OR PROPOSED CHANGES: keep the standards short and actionable, as an index rather than a copy of the whole repository. Open with what the standards cover (no heading that repeats the skill's name), state the rules that always apply to work in the project, and say when to read each detailed reference page, skill, or repository document. Give a new project standards skill a clear title (such as "<Project Name> standards") and a `use_for` saying it holds the project's standards and is handed over with the project. When the project already has a standards skill attached, draft concrete edits to that existing skill rather than a second project standards skill. When offering to attach a shared standards skill found in step 2, leave the shared rules in the shared skill and do not repeat them in the project's own draft.

STEP 5, SHOW THE DRAFT AND GET APPROVAL: present to the user (1) any shared standards skill already in the workspace you offer to attach to this project and what it covers, (2) the full drafted standards skill (title, `use_for`, and body) or the exact edits to the project's existing standards skill, and (3) the software project they will apply to. Ask for their approval before making any change. <!-- include: standards-ask-first --> Wait for their yes; if they decline or ask for revisions, revise without writing anything.

STEP 6, CREATE OR UPDATE, AND ATTACH: once the user approves, apply only what they approved. Attach each approved shared standards skill to the software project with `attached_to`. If the project had no project standards skill of its own and the user approved the draft, create the skill node and its body paragraphs, and attach it to the software project with `attached_to` (do not attach project standards to a node type). If the project already had a standards skill and the user approved the edits, update that existing skill in place rather than creating a second one. <!-- include: standards-apply -->

STEP 7, VERIFY AN ISSUE RETURNS THE STANDARDS: confirm that reading an issue of the project with its context returns the approved standards skill(s). <!-- include: standards-verify -->

WHEN DONE: tell the user which standards skill(s) were created, updated, or attached to the project, and confirm that reading an issue of the project returns them.
