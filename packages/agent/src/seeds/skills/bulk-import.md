---
# The body of the Bulk Import skill, including the shared
# no-followup-search success rule.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0a
title: Bulk Import
use_for: >-
  Import documents and create node hierarchies from markdown. Use when user
  wants to import, bulk create, or create nodes from a markdown document, or
  to put a document, a page or a Google Doc into NodeSpace, copy it here, or
  save it as nodes.
# Without this, "file these under the Q3 folder" ranked Bulk Import first
# (0.837 over Organization's 0.834), since the sentence above about putting a
# page into NodeSpace is the nearest wording to filing something. With it Bulk
# Import falls to 0.796 and Organization leads with 0.834, which
# `filing_requests_route_organization` in
# `tests/it/live_skill_retrieval_stability.rs` holds.
not_for: File, move or group nodes that already exist under a folder or collection.
tools:
  - create_nodes_from_markdown
max_iterations: 2
role: tool
---
When importing a document, putting a document or a copied page into NodeSpace, or creating multiple nodes from markdown:

<!-- include: bulk-import-steps -->

SUCCESS: <!-- include: bulk-import-no-followup-search -->
