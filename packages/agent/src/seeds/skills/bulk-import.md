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
tools:
  - create_nodes_from_markdown
max_iterations: 2
role: tool
---
When importing a document, putting a document or a copied page into NodeSpace, or creating multiple nodes from markdown:

<!-- include: bulk-import-steps -->

SUCCESS: <!-- include: bulk-import-no-followup-search -->
