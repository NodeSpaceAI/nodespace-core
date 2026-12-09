---
# Argument shape (which fields to omit, enum value casing, the
# `title_template` placeholder rule) lives on `create_schema`'s own
# tool-schema descriptions (`local_agent/tools.rs`) — ADR-064 rule 1 — so
# the rules that state only that shape (`no-name-title-field`,
# `name-placeholder-exception`, `fields-from-request-only`, `enum-format`)
# are not included in the body: duplicating a schema-stated rule into
# prose is how the two drifted before (the `coreValues`/`core_values`
# contradiction ADR-064 records). The worked JSON examples moved the same
# way, onto `create_schema`'s own description, per ADR-038 Finding 2 (the
# model reproduces the worked example's pattern, so the example belongs
# where the model reads it right before calling).
#
# What the body holds is procedure: which tool to call, in what order, and
# facts about the API's response contract (already-exists, validation-error
# retry) that a schema cannot express. Those rules are included from
# [`crate::skill_rules`], so they cannot drift from what an agent
# outside the app reads: this skill fetched in its CLI form, and the
# "Schema inspection and management" section of
# `packages/skill/references/cli.md`, which renders the same rules.
#
# `SCHEMA_RULES_NOT_IN_PROMPT` (test-only, in `skill_pipeline.rs`) is the
# explicit, reviewed record of every `SCHEMA_RULES` entry the body
# deliberately does not include — see its own doc comment for why a
# hand-maintained list, rather than nothing, is the guard.
#
# The description opens with the tracking verb itself. It said
# "keep track of" and never "start tracking", and "start tracking
# planning cycles" placed this skill fourth at 0.778, behind Graph
# Editing, Relationship Management and Node Creation:
# `create_schema` left the surface and the turn retried
# `create_node` until it gave up. With the opening it leads at
# 0.872, and leads the other tracking requests measured beside it
# by 0.01 to 0.06.
#
# Two words and no more. "Start tracking or begin tracking a new
# kind of thing: …" won the same requests by margins no larger
# and also lifted this skill by about 0.03 on requests of every
# kind, enough to lead a request to move one record's date over
# Graph Editing (0.799 against 0.793). The verb moved inside
# the existing sentence ("…a structured way to start tracking,
# keep track of…") did not win the tracking requests at all.
#
# It has two measured costs, both on requests naming a spec, which
# this description lists: "mark the offline sync spec as signed
# off" led with Graph Editing by 0.017 and now leads with this
# skill by 0.001, and "add the offline sync spec to the specs for
# this cycle" led with Node Creation by 0.006 and now leads with
# this skill by 0.005. The tool each needs is still offered, but
# without its declared fields: those come only from the candidates
# at the turn's top score (`routing::declare_write_tool_fields`),
# and that is now this skill. What Stage 2 does with either
# request was not measured.
#
# A third cost is not of the opening but of the embedding: a new
# kind of record whose nouns are another skill's subject leads
# with that skill. "keep track of incident postmortems with
# severity and review date" leads with Graph Editing, 0.889 to
# 0.868. Naming the details a new kind carries here ("…such as a
# priority, an owner, or a date") lifted this skill on requests of
# every kind, as the longer opening did, and was not kept. No
# wording here pays that cost: routing reads the request's shape
# off the query and searches for this skill by its capability
# (`routing::is_new_kind_shaped`, `routing::retrieve_candidates`).
# What was measured is on
# `a_new_kind_of_record_with_named_details_leads_with_schema_creation`.
# Guarded in `tests/it/live_skill_retrieval_stability.rs` by
# `start_tracking_requests_route_schema_creation`,
# `tracking_one_existing_record_still_reaches_a_record_skill`,
# `updates_to_one_record_do_not_lead_with_schema_creation`,
# `adds_to_an_existing_list_keep_a_skill_that_can_create` and
# `a_new_kind_of_record_with_named_details_leads_with_schema_creation`.
#
# The `not_for` names the two requests that share this skill's
# nouns and define nothing: one more record of a kind that is
# already there, and a saved view. Without it "add a new
# customer called Harbor Freight" led with this skill (0.745
# over Node Creation's 0.737); with it Node Creation leads and
# this skill scores 0.718. Its measured cost is "create a record
# of who made which architecture decision", a tracking request
# worded as one record, which this skill led at 0.897 and now
# ranks third on at 0.844.
#
# The quoted phrases that end the `use_for` ("…or says 'new
# type', 'node type', …, 'rename a field'") read as a list of
# trigger words, and they are measured. Without them "add a
# priority field to the ticket type" no longer leads with this
# skill, "add a priority field to my invoices" leaves it out of
# the candidates (Graph Editing 0.820, Organization 0.798, Node
# Creation 0.786), and "set up a board of tickets by status", a
# saved view, leads with it. They stay.
#
# Wording is measured here as it was for Graph Editing. "Add
# another one of a kind that is already tracked." fixed the same
# request and dropped this skill out of the window on four of
# its own ("track architecture decisions and who made them"
# among them); naming "customer, ticket or invoice" dropped it
# on "add a priority field to my invoices". Guarded by
# `one_more_record_or_a_saved_view_does_not_lead_with_schema_creation`
# and `schema_creation_not_for_leaves_tracking_scores_unchanged`.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c03
title: Schema Creation
use_for: >-
  Start tracking: set up a structured way to keep track of, log, or maintain
  records for a kind of thing the user hasn't stored before — specs, sprints,
  releases, tickets, or any recurring category of item with its own details to
  fill in. Also covers defining a new entity type or schema with custom
  fields, enums, and relationships, or modifying an existing schema. Use when
  the user wants a place to record or organize instances of something new, or
  says 'new type', 'node type', 'define fields', 'create schema', 'update
  schema', 'add a field', 'rename a field', or wants to design or change a
  kind of entity like Spec, Ticket, or ADR.
tools:
  - create_schema
  - update_schema
  - get_node
max_iterations: 3
not_for: Add one record of a kind that already exists. Save a view, a filter or a query.
role: tool
---
<!-- include: schema-creation-call -->

<!-- include: one-schema-per-request -->

<!-- include: creating-two-linked-types -->

<!-- include: schema-already-exists -->

<!-- include: schema-validation-error-retry -->

<!-- include: edit-dont-recreate -->

<!-- include: add-enum-values -->

<!-- include: rename-vs-relabel -->

<!-- include: delete-a-schema -->

<!-- include: extends-schema-composition -->

<!-- include: relationship-vs-field --> <!-- include: target-type-must-exist -->

<!-- include: grouping-is-collections -->

<!-- include: title-template-placeholders -->

<!-- include: unique-field-flags -->
