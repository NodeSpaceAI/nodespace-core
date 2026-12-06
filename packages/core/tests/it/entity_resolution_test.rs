//! Entity resolution: turning a name in a message into the node that bears it.
//!
//! These drive `resolve_entities_by_title` against a real database, which is
//! the only way to exercise what actually decides the answer — FTS5's
//! tokenizer, its bm25 ranking, and the `node_title_fts` triggers. The
//! rendering side (how a resolution reaches the prompt, and the
//! no-match-vs-did-not-run distinction) is unit-tested in `context_ops`.
//!
//! The precision question this tier had to answer before it could be built:
//! *when an entity exists and is named in a message, does a title search find
//! it — and not everything else?* The cases below are that measurement, run
//! against a seeded workspace rather than against fixture prompts whose
//! entities are absent from the graph by design.

#[cfg(test)]
mod entity_resolution_tests {
    use anyhow::Result;
    use nodespace_core::db::SqliteStore;
    use nodespace_core::models::Node;
    use nodespace_core::ops::context_ops::{
        build_workspace_context, EntityResolution, ENTITIES_NOT_SHOWN_MARKER, MAX_RESOLVED_ENTITIES,
    };
    use nodespace_core::services::NodeService;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// Returns the SERVICE as well as the store: `title` is computed by
    /// `NodeService::create_node` (crud.rs), not by the raw store insert, so a
    /// fixture seeded through the store alone carries a NULL title and is
    /// invisible to this index. Seeding through the service is also what the
    /// real write path does.
    async fn create_test_store() -> Result<(Arc<SqliteStore>, Arc<NodeService>, TempDir)> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await?);
        let service = NodeService::new(&mut store).await?;
        Ok((store, Arc::new(service), temp_dir))
    }

    /// Seed an entity through the service, so `compute_title` runs and the
    /// node lands in `node_title_fts` under its name.
    async fn seed_entity(
        service: &Arc<NodeService>,
        node_type: &str,
        name: &str,
    ) -> Result<String> {
        let node = Node::new(node_type.to_string(), name.to_string(), json!({}));
        let id = node.id.clone();
        service.create_node(node).await?;
        Ok(id)
    }

    /// The motivating case: a name buried in an ordinary sentence resolves to
    /// the node that bears it, and the surrounding words do not drag in
    /// everything else.
    #[tokio::test]
    async fn a_named_entity_in_a_sentence_resolves_to_its_node() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let northwind = seed_entity(&service, "text", "Northwind Trading").await?;
        seed_entity(&service, "text", "Contoso Ltd").await?;
        seed_entity(&service, "text", "Fabrikam Inc").await?;

        let hits = store
            .resolve_entities_by_title("Add Northwind Trading to the companies we sell to", 12)
            .await?;

        assert_eq!(
            hits.first().map(|h| h.id.as_str()),
            Some(northwind.as_str()),
            "the named entity must rank first, got: {hits:?}"
        );
        Ok(())
    }

    /// Ambiguity is returned, not resolved. One name on two types is the case
    /// the caller most needs to see; collapsing it here would silently pick.
    #[tokio::test]
    async fn one_name_on_two_types_returns_both() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        seed_entity(&service, "text", "Acme").await?;
        seed_entity(&service, "task", "Acme").await?;

        let hits = store
            .resolve_entities_by_title("what's happening with Acme", 12)
            .await?;

        assert_eq!(
            hits.len(),
            2,
            "both same-named nodes must come back, got: {hits:?}"
        );
        Ok(())
    }

    /// A partial name still reaches its node. "the Northwind deal" shares only
    /// one token with "Northwind Trading", which is why the query ORs its
    /// tokens rather than ANDing them.
    #[tokio::test]
    async fn a_partial_name_still_resolves() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let id = seed_entity(&service, "text", "Northwind Trading").await?;

        let hits = store
            .resolve_entities_by_title("when did we sign the Northwind deal", 12)
            .await?;

        assert_eq!(hits.first().map(|h| h.id.as_str()), Some(id.as_str()));
        Ok(())
    }

    /// A message naming nothing in the graph resolves to nothing. This is the
    /// signal that means CREATE, so it must be empty rather than a weak match.
    #[tokio::test]
    async fn a_message_naming_no_entity_resolves_to_nothing() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        seed_entity(&service, "text", "Northwind Trading").await?;

        let hits = store
            .resolve_entities_by_title("what should I work on today", 12)
            .await?;

        assert!(
            hits.is_empty(),
            "a message naming nothing must resolve to nothing, got: {hits:?}"
        );
        Ok(())
    }

    /// Stop words alone must not match. "the companies we sell to" is all
    /// filler; without stop-word filtering a common word would drag in every
    /// node whose title happens to contain it.
    #[tokio::test]
    async fn stop_words_alone_do_not_resolve() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        seed_entity(&service, "text", "The Big Project").await?;

        let hits = store
            .resolve_entities_by_title("what is the to of in on", 12)
            .await?;

        assert!(
            hits.is_empty(),
            "a message of pure stop words must resolve to nothing, got: {hits:?}"
        );
        Ok(())
    }

    /// An archived node is not a live entity. Resolving a name to one would
    /// pull something the user has put away back into the turn as if current.
    #[tokio::test]
    async fn archived_nodes_are_not_resolved() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let id = seed_entity(&service, "text", "Northwind Trading").await?;
        store
            .update_node(
                &id,
                nodespace_core::NodeUpdate::new().with_lifecycle_status("archived".to_string()),
                None,
                nodespace_core::WriteContext::default(),
            )
            .await?;

        let hits = store
            .resolve_entities_by_title("Add Northwind Trading to the list", 12)
            .await?;

        assert!(
            hits.is_empty(),
            "an archived node must not resolve, got: {hits:?}"
        );
        Ok(())
    }

    /// Schemas and dates are titled so search can find them, but neither is an
    /// entity: "the list" must not resolve to the Ordered List schema, and a
    /// number must not resolve to the date pages whose ISO titles contain it.
    #[tokio::test]
    async fn schemas_and_dates_are_not_resolved() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        service.ensure_date_exists("2026-09-23").await?;

        let hits = store
            .resolve_entities_by_title("Add a task for the 23 people on the ordered list", 12)
            .await?;

        assert!(
            hits.iter()
                .all(|h| h.node_type != "schema" && h.node_type != "date"),
            "neither a schema nor a date may resolve as an entity, got: {hits:?}"
        );
        Ok(())
    }

    /// A tool node is titled with its function name, which is the verb and
    /// noun of an ordinary request. It is something the agent calls, never a
    /// record the message names.
    #[tokio::test]
    async fn tools_are_not_resolved() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let tool = Node::new(
            "tool-native".to_string(),
            "create_node".to_string(),
            json!({ "handler": "create_node" }),
        );
        let tool_id = tool.id.clone();
        service.create_node(tool).await?;
        let titled = service.get_node(&tool_id).await?.and_then(|n| n.title);
        assert_eq!(
            titled.as_deref(),
            Some("create_node"),
            "the tool is titled, so only the type keeps it out"
        );
        let task = seed_entity(&service, "task", "Create the release node").await?;

        let hits = store
            .resolve_entities_by_title(
                "Create a new node called 'Review the sync protocol spec'",
                12,
            )
            .await?;

        assert!(
            hits.iter().all(|h| h.node_type != "tool-native"),
            "a tool may not resolve as an entity, got: {hits:?}"
        );
        assert!(
            hits.iter().any(|h| h.id == task),
            "a record sharing the same words still resolves, got: {hits:?}"
        );
        Ok(())
    }

    /// A body node that merely MENTIONS a name is not an entity. A node with a
    /// parent carries no title (`compute_title` returns None for a non-root
    /// node of a content-titled type), so it never enters `node_title_fts` and
    /// a title search for the name it contains finds nothing.
    ///
    /// The create path has to supply rootness to the title computation rather
    /// than derive it: the node row is inserted before its parent edge, in the
    /// same transaction, so a store lookup at insert time sees no parent and
    /// would title the child with its own body text.
    #[tokio::test]
    async fn a_body_node_mentioning_the_name_is_not_an_entity() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let parent = seed_entity(&service, "text", "Meeting Notes").await?;
        let child = Node::new(
            "text".to_string(),
            "we should call Northwind Trading about the renewal".to_string(),
            json!({}),
        );
        service
            .create_node_with_parent(nodespace_core::services::CreateNodeParams {
                id: Some(child.id.clone()),
                node_type: child.node_type.clone(),
                content: child.content.clone(),
                parent_id: Some(parent.clone()),
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: child.properties.clone(),
                lifecycle_status: None,
            })
            .await?;

        let stored = store.get_node(&child.id).await?.expect("child was created");
        assert_eq!(stored.title, None, "a child node carries no title");

        let hits = store
            .resolve_entities_by_title("Northwind Trading", 12)
            .await?;
        assert!(
            hits.is_empty(),
            "a body node must not resolve as an entity: {hits:?}"
        );
        Ok(())
    }

    /// A name late in a long message still resolves.
    ///
    /// The token budget is taken from the FRONT of the message, so anything
    /// ahead of the name competes with it. This is the shape that made the
    /// tier inert on every turn but the first: the daemon was passing the
    /// BLENDED retrieval query — up to two prior conversational turns
    /// prepended before the current message — and those turns consumed the
    /// whole budget. "Add Northwind Trading to the companies we sell to"
    /// tokenised to `set up new type places hold`, the prior turn's opening
    /// words, and the entity never reached the index.
    ///
    /// Worse than failing silent: empty candidates render as "none found",
    /// which asserts the named thing does not EXIST. A lookup that could not
    /// see the name would have been laundered into an instruction to create a
    /// duplicate.
    ///
    /// `build_workspace_context` now takes the current message separately for
    /// this reason. This test pins the property that fix depends on — that a
    /// name preceded by other words is still found — at the level where the
    /// truncation actually happens.
    #[tokio::test]
    async fn a_name_late_in_a_long_message_still_resolves() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let id = seed_entity(&service, "text", "Northwind Trading").await?;

        // Deliberately more leading non-stop-word tokens than the resolver's
        // budget, so a front-truncating implementation cannot reach the name.
        let message = "set up new type places hold events booking capacity \
                       roster venue schedule then add Northwind Trading";

        let hits = store.resolve_entities_by_title(message, 12).await?;

        assert_eq!(
            hits.first().map(|h| h.id.as_str()),
            Some(id.as_str()),
            "a name after many leading words must still resolve — if this fails, \
             the token budget is being consumed before the entity: {hits:?}"
        );
        Ok(())
    }

    /// Two multi-token names in one message both resolve.
    ///
    /// This is what the token cap has to be wide enough for. Entity names run
    /// to two or three tokens apiece, so a message naming two of them needs
    /// room for both — a cap tight enough to hold only the first would make
    /// the second silently unresolvable, and "resolved to nothing" is rendered
    /// as a positive claim that it does not exist.
    #[tokio::test]
    async fn two_multi_token_names_in_one_message_both_resolve() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let northwind = seed_entity(&service, "text", "Northwind Trading").await?;
        let contoso = seed_entity(&service, "text", "Contoso Holdings").await?;

        let hits = store
            .resolve_entities_by_title("move Northwind Trading under Contoso Holdings", 12)
            .await?;

        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert!(
            ids.contains(&northwind.as_str()) && ids.contains(&contoso.as_str()),
            "both named entities must resolve — a cap too tight drops the second \
             and renders it as nonexistent: {hits:?}"
        );
        Ok(())
    }

    /// Three two-token names fill the token cap exactly, and the third is
    /// searched whole, so the named node outranks another node sharing one of
    /// its words. Searched as `riverside` alone, the two would tie.
    #[tokio::test]
    async fn the_third_name_in_a_message_outranks_a_node_sharing_one_word() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        seed_entity(&service, "text", "Northwind Trading").await?;
        seed_entity(&service, "text", "Contoso Ltd").await?;
        let hall = seed_entity(&service, "text", "Riverside Hall").await?;
        let cafe = seed_entity(&service, "text", "Riverside Cafe").await?;

        let hits = store
            .resolve_entities_by_title(
                "Link Northwind Trading and Contoso Ltd to the Riverside Hall event",
                12,
            )
            .await?;

        let score = |id: &str| hits.iter().find(|h| h.id == id).map(|h| h.score);
        let (Some(hall_score), Some(cafe_score)) = (score(&hall), score(&cafe)) else {
            panic!("both Riverside nodes share a searched token and must match: {hits:?}");
        };
        // bm25 is negative; more negative is better.
        assert!(
            hall_score < cafe_score,
            "Riverside Hall must outrank Riverside Cafe — a tie means the name \
             was searched as `riverside` alone: {hits:?}"
        );
        Ok(())
    }

    /// KNOWN RESIDUAL, pinned so it is visible rather than folklore.
    ///
    /// Token selection keeps capitalised runs whole, which fixes the case
    /// where the filler competing for the budget is lowercase, and skips a
    /// capitalised filler run too long to fit. It cannot tell a name from
    /// Title Case filler broken into SHORT runs by stop words: "Update",
    /// "Customer Record" and "Billing Team" fill the budget first, and
    /// Northwind Trading gets only its leading token.
    ///
    /// Less severe than the bug it replaced, in the way that matters: this
    /// degrades to a WEAK match rather than to `NoMatch`, so it does not
    /// produce a false "this does not exist" claim that would license creating
    /// a duplicate. The entity is still found here, just not ranked first.
    ///
    /// If a future change makes the entity rank first, invert the assertion —
    /// that is an improvement, not a regression.
    #[tokio::test]
    async fn a_title_case_message_can_outrank_the_entity_with_filler() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        seed_entity(&service, "text", "Northwind Trading").await?;
        seed_entity(&service, "text", "Customer Record").await?;

        let hits = store
            .resolve_entities_by_title(
                "Could You Update The Customer Record For The Billing Team At Northwind Trading",
                12,
            )
            .await?;

        assert!(
            !hits.is_empty(),
            "the residual degrades ranking, not resolution — an empty result here \
             would mean a false 'does not exist': {hits:?}"
        );
        Ok(())
    }

    /// Three names that each exist as two types tie on six candidates, one
    /// more than the cap, so the cap drops one by tie order alone. The
    /// rendered tier must say so: without the note, the surviving copy of the
    /// cut name reads as the only one, and the model acts on it unprompted.
    #[tokio::test]
    async fn a_same_name_candidate_cut_by_the_cap_is_announced() -> Result<()> {
        let (_store, service, _t) = create_test_store().await?;
        for name in [
            "Northwind Trading",
            "Contoso Holdings",
            "Fabrikam Industries",
        ] {
            seed_entity(&service, "text", name).await?;
            seed_entity(&service, "task", name).await?;
        }
        // Decoys sharing one word with a name: the OR'd lookup returns them
        // and the cutoff drops them. They are not comparable matches, so they
        // must not count toward the note, or it would fire on nearly every
        // list and stop meaning anything.
        for decoy in [
            "Trading terms for new customers",
            "Quarterly holdings review",
            "Industries we target",
        ] {
            seed_entity(&service, "text", decoy).await?;
        }
        let q = "link Northwind Trading, Contoso Holdings and Fabrikam Industries to the Q3 plan";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        let EntityResolution::Resolved {
            entities,
            not_shown,
        } = &ctx.resolved_entities
        else {
            panic!("all three names exist: {:?}", ctx.resolved_entities);
        };
        assert_eq!(entities.len(), MAX_RESOLVED_ENTITIES, "{entities:?}");
        assert_eq!(
            *not_shown, 1,
            "only the sixth tied candidate counts — the cutoff's decoys do not"
        );

        let out = ctx.format_for_prompt(4000);
        assert!(
            out.contains(ENTITIES_NOT_SHOWN_MARKER),
            "a cut list must say it was cut: {out}"
        );
        Ok(())
    }

    /// The owner goes first, and a full list stays at the cap: the weakest match
    /// is cut and counted as not shown, so the list does not claim to be whole.
    #[tokio::test]
    async fn the_owner_joining_a_full_list_keeps_the_cap_and_counts_the_cut() -> Result<()> {
        let (_store, service, _t) = create_test_store().await?;
        for name in [
            "Northwind Trading",
            "Contoso Holdings",
            "Fabrikam Industries",
        ] {
            seed_entity(&service, "text", name).await?;
            seed_entity(&service, "task", name).await?;
        }
        let owner = service
            .set_local_person_identity("Mara", "Quint", "")
            .await?
            .id;
        let q = "link Northwind Trading, Contoso Holdings and Fabrikam Industries to me";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        let EntityResolution::Resolved {
            entities,
            not_shown,
        } = &ctx.resolved_entities
        else {
            panic!("names exist: {:?}", ctx.resolved_entities);
        };
        assert_eq!(entities.len(), MAX_RESOLVED_ENTITIES, "{entities:?}");
        assert_eq!(entities[0].id, owner, "{entities:?}");
        assert_eq!(
            *not_shown, 2,
            "the sixth tie and the match the owner displaced"
        );
        Ok(())
    }

    /// A name that exists nowhere, beside "me": the list holds the owner alone.
    /// The "none found" statement is not made for the other name; the guidance
    /// to check each name in the message against the list covers a name that is
    /// not in it, as it does when some other name matched.
    #[tokio::test]
    async fn a_missing_name_beside_me_leaves_the_owner_alone_in_the_list() -> Result<()> {
        let (_store, service, _t) = create_test_store().await?;
        let owner = service
            .set_local_person_identity("Mara", "Quint", "")
            .await?
            .id;
        let q = "assign the Zebulon Dynamics account to me";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        match &ctx.resolved_entities {
            EntityResolution::Resolved { entities, .. } => {
                let ids: Vec<&str> = entities.iter().map(|e| e.id.as_str()).collect();
                assert_eq!(ids, [owner.as_str()], "{entities:?}");
            }
            other => panic!("expected the owner alone, got {other:?}"),
        }
        Ok(())
    }

    /// A message naming a person gets, beside the person's id, how a task
    /// reaches a person. A task's `assignee` is the other end of the person's
    /// `tasks`, declared on neither schema the prompt shows, so the id alone
    /// leaves the model to guess a property for it.
    #[tokio::test]
    async fn a_resolved_person_brings_the_links_from_tasks() -> Result<()> {
        let (_store, service, _t) = create_test_store().await?;
        service
            .create_node(Node::new(
                "person".to_string(),
                String::new(),
                json!({ "first_name": "Anoop", "last_name": "Nair" }),
            ))
            .await?;
        let q = "How many tasks are assigned to Anoop?";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        let links = ctx
            .entity_links
            .iter()
            .find(|l| l.node_type == "person")
            .expect("a resolved person has links");
        // The message is about tasks, so the person's other links (chat
        // messages, pins) are left out: tasks are the only source listed.
        let sources: Vec<&str> = links.from.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(sources, ["task"], "{links:?}");
        let names = &links.from[0].1;
        assert!(names.contains(&"assignee".to_string()), "{names:?}");

        let out = ctx.format_for_prompt(4000);
        assert!(out.contains("person: task via"), "{out}");
        assert!(out.contains("assignee"), "{out}");
        Ok(())
    }

    /// The same holds for a second core type: a project's tasks are declared on
    /// the project, so a task's `project` is the derived other side and appears
    /// on no schema line the prompt shows.
    #[tokio::test]
    async fn a_resolved_project_brings_the_links_from_tasks() -> Result<()> {
        let (_store, service, _t) = create_test_store().await?;
        service
            .create_node(Node::new(
                "project".to_string(),
                "Apollo launch".to_string(),
                json!({}),
            ))
            .await?;
        let q = "How many tasks are in the Apollo launch project?";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        let links = ctx
            .entity_links
            .iter()
            .find(|l| l.node_type == "project")
            .expect("a resolved project has links");
        let sources: Vec<&str> = links.from.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(sources, ["task"], "{links:?}");
        let names = &links.from[0].1;
        assert!(names.contains(&"project".to_string()), "{names:?}");

        let out = ctx.format_for_prompt(4000);
        assert!(out.contains("project: task via"), "{out}");
        Ok(())
    }

    /// "me" names no title, so resolution by name finds nothing for it. The
    /// person using the workspace is brought in anyway, with the same id and
    /// links a named person gets: a task's assignee is the derived other side
    /// of the person's `tasks`, which no schema line the prompt shows spells out.
    #[tokio::test]
    async fn a_message_saying_me_brings_the_owner_with_the_links_from_tasks() -> Result<()> {
        let (_store, service, _t) = create_test_store().await?;
        let owner = service
            .set_local_person_identity("Mara", "Quint", "")
            .await?
            .id;
        let q = "How many tasks are assigned to me?";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        match &ctx.resolved_entities {
            EntityResolution::Resolved { entities, .. } => {
                assert_eq!(entities.len(), 1, "{entities:?}");
                assert_eq!(entities[0].id, owner, "{entities:?}");
                assert_eq!(entities[0].node_type, "person");
            }
            other => panic!("expected the owner resolved, got {other:?}"),
        }
        let links = ctx
            .entity_links
            .iter()
            .find(|l| l.node_type == "person")
            .expect("the owner has links");
        assert!(
            links.from.iter().any(|(source, _)| source == "task"),
            "{links:?}"
        );
        let out = ctx.format_for_prompt(4000);
        assert!(out.contains(&owner), "{out}");
        Ok(())
    }

    /// Where another build supplies the current person, "me" resolves to
    /// that person, not to the owner of the database.
    #[tokio::test]
    async fn a_message_saying_me_brings_a_supplied_current_person() -> Result<()> {
        struct SignedIn(std::sync::Mutex<Option<String>>);
        impl nodespace_core::extensions::CurrentPerson for SignedIn {
            fn current_person(&self, _database: &std::path::Path) -> Option<String> {
                self.0.lock().unwrap().clone()
            }
        }
        let signed_in = Arc::new(SignedIn(std::sync::Mutex::new(None)));
        let temp_dir = TempDir::new()?;
        let mut store = Arc::new(SqliteStore::new(temp_dir.path().join("test.db")).await?);
        let service = Arc::new(
            NodeService::new_with_extensions(
                &mut store,
                &nodespace_core::extensions::DataExtensions::none()
                    .current_person(signed_in.clone()),
            )
            .await?,
        );
        let owner = service
            .set_local_person_identity("Mara", "Quint", "")
            .await?
            .id;
        let ada = service
            .create_node(Node::new(
                "person".to_string(),
                String::new(),
                json!({"first_name": "Ada", "last_name": "Lovelace"}),
            ))
            .await?;
        *signed_in.0.lock().unwrap() = Some(ada.clone());
        let q = "How many tasks are assigned to me?";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        match &ctx.resolved_entities {
            EntityResolution::Resolved { entities, .. } => {
                assert_eq!(entities.len(), 1, "{entities:?}");
                assert_eq!(entities[0].id, ada, "{entities:?}");
                assert_ne!(entities[0].id, owner);
            }
            other => panic!("expected the supplied person resolved, got {other:?}"),
        }
        Ok(())
    }

    /// Only the first-person words count, not words that contain them.
    #[tokio::test]
    async fn words_that_merely_contain_me_or_my_do_not_bring_the_owner() -> Result<()> {
        let (_store, service, _t) = create_test_store().await?;
        service
            .set_local_person_identity("Mara", "Quint", "")
            .await?;
        let q = "Schedule the meeting about the mystery";

        let ctx = build_workspace_context(&service, None, Some(q), Some(q)).await?;

        assert!(
            !matches!(&ctx.resolved_entities, EntityResolution::Resolved { entities, .. }
                if entities.iter().any(|e| e.node_type == "person")),
            "{:?}",
            ctx.resolved_entities
        );
        Ok(())
    }

    /// The limit is honoured, so one common word cannot flood the caller.
    #[tokio::test]
    async fn the_limit_bounds_the_result_set() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        for i in 0..10 {
            seed_entity(&service, "text", &format!("Project Alpha {i}")).await?;
        }

        let hits = store.resolve_entities_by_title("Project Alpha", 3).await?;

        assert_eq!(hits.len(), 3, "limit must bound the result set");
        Ok(())
    }

    /// An exact, shorter title outranks a longer one containing it. bm25
    /// length-normalizes, which is what makes "Acme" beat "Acme Holdings
    /// International" for the query "Acme" — the behaviour the tier relies on
    /// to put the most likely referent first.
    #[tokio::test]
    async fn an_exact_title_outranks_a_longer_one_containing_it() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        seed_entity(&service, "text", "Acme Holdings International Group").await?;
        let exact = seed_entity(&service, "text", "Acme").await?;

        let hits = store.resolve_entities_by_title("Acme", 12).await?;

        assert_eq!(
            hits.first().map(|h| h.id.as_str()),
            Some(exact.as_str()),
            "the exact title must rank first, got: {hits:?}"
        );
        Ok(())
    }

    /// A type word names a kind of record, not one record. "task" is shared by
    /// every seeded play that mentions a task, so a request to create a task
    /// must not list them as the things it mentions.
    #[tokio::test]
    async fn a_type_word_alone_does_not_resolve_seeded_plays() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        for title in [
            "Block starting a task that is blocked",
            "Require a completed checklist before finishing a task",
            "Complete a parent task when all its children are done",
        ] {
            seed_entity(&service, "play", title).await?;
        }
        let control = store
            .resolve_entities_by_title("turn off the Block starting play", 12)
            .await?;
        assert!(
            control.iter().any(|h| h.node_type == "play"),
            "the plays must be findable by their own words: {control:?}"
        );

        for message in [
            "Create a new task called 'Review the sync protocol spec'",
            "add a task for the release",
            "show my tasks",
        ] {
            let hits = store.resolve_entities_by_title(message, 12).await?;
            assert!(
                hits.iter().all(|h| h.node_type != "play"),
                "{message:?} resolved a play on a type word: {hits:?}"
            );
        }
        let only_type_words = store.resolve_entities_by_title("the tasks", 12).await?;
        assert!(only_type_words.is_empty(), "got: {only_type_words:?}");
        Ok(())
    }

    /// A record whose whole title is type words is named by them.
    #[tokio::test]
    async fn a_record_titled_with_type_words_still_resolves() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let record = seed_entity(&service, "text", "Project plan").await?;

        let hits = store
            .resolve_entities_by_title("open the project plan", 12)
            .await?;
        assert!(
            hits.iter().any(|h| h.id == record),
            "the record must resolve, got: {hits:?}"
        );
        Ok(())
    }

    /// Dropping the type word must not lose a play the message names.
    #[tokio::test]
    async fn a_play_named_by_its_own_words_still_resolves() -> Result<()> {
        let (store, service, _t) = create_test_store().await?;
        let play = seed_entity(&service, "play", "Roll over unfinished tasks daily").await?;

        let hits = store
            .resolve_entities_by_title("turn off the unfinished tasks play", 12)
            .await?;
        assert!(
            hits.iter().any(|h| h.id == play),
            "the named play must resolve, got: {hits:?}"
        );
        Ok(())
    }
}
