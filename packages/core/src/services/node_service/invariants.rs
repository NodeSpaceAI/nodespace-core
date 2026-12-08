//! Synchronous, pre-commit invariant-rule dispatch (ADR-060 §1).
//!
//! Called after the node row lands on the open transaction but before
//! `with_transaction` commits it: from `crud.rs`'s `create_node_in_tx` for a
//! bare create, and through
//! [`NodeService::dispatch_creation_rules_after_edges_in_tx`] for a create
//! that places, files, links or comments with the node in the same call,
//! once those edges have landed. Schema creation is the exception: a schema
//! node's rules run before `handle_create_schema` writes its relationship
//! declarations. Looks up
//! any `RuleClass::Invariant` rules whose trigger matches the node just
//! created, evaluates their conditions, and runs their actions through the
//! transaction-scoped executor (`playbook::actions::execute_actions_in_tx`).
//! An action failure returns `Err`, which propagates out through
//! `create_node_in_tx` and `with_transaction`'s `?`, rolling back the whole
//! transaction — the node this dispatch ran for was never durably created.
//! Every bulk write path in `bulk.rs` dispatches through these same helpers,
//! inside the one transaction that holds its whole batch, so a single row's
//! rejection fails the entire batch: the reactive engine never runs an
//! invariant rule, so a write path that skipped this dispatch would leave
//! the rule unevaluated for good.
//! A `reject` action (ADR-060 §2) firing is reported as a distinct
//! `NodeServiceError::PlayRuleRejected`, not the generic
//! `InvariantRuleFailed` every other action failure produces — see
//! `execute_matched_invariant_rules`, the shared execution core every
//! synchronous dispatch path (this one and, eventually, `update_node`'s) runs
//! through.
//!
//! Deliberately NOT part of `playbook::engine`'s post-commit `mpsc` queue:
//! that queue is async and after-the-fact by construction, exactly what an
//! invariant rule must not be (see `playbook::engine`'s module doc for why
//! the two paths are architecturally separate). Symmetrically,
//! `playbook::engine::PlaybookEngine::handle_event` filters
//! `RuleClass::Invariant` OUT of what it enqueues onto that mpsc queue for a
//! local event — dispatch here has already fully handled it (or, for a
//! sync-applied event, `handle_event`'s repair-and-log branch has) — so an
//! invariant rule is never run twice.
//!
//! A write's rules read the graph through the write's own transaction
//! ([`GraphResolver::reading_through`](crate::playbook::graph_resolver::GraphResolver)),
//! so a condition sees what the write has made so far and not yet
//! committed. A create that places, files or links the node in the same call
//! is checked once its parent edge, collections and links are in place, so a
//! rule reads the node as it will commit: a decision created as accepted with
//! an open issue linked in the same call passes the acceptance rule.
//!
//! The order within such a create: each edge's own `relationship_added`
//! invariant rules run as that edge lands, so they run before the node's
//! `node_created` rules, and the creation rules then read the node as those
//! edge rules left it.

use super::*;
use crate::playbook::types::{NodeEventType, RelEventType, RuleClass, TriggerKey};

/// How the shared loop treats a matched rule's actions.
#[derive(Clone, Copy)]
pub(crate) enum InvariantRun<'a, 't> {
    /// A write: every action runs inside the write's transaction.
    Write(&'a NodeServiceTx<'t>),
    /// A dry run (ADR-094 §9): conditions are evaluated as on a write, and
    /// of the actions only `reject` is carried out. Nothing is written.
    ConditionsOnly,
}

/// What a dry run of an update found (ADR-094 §9).
///
/// A prediction, not a guarantee: the graph can change before the write is
/// made, and the rule on the write is what decides. It covers rejections
/// only. An action other than `reject` is not carried out, so a failure such
/// an action would have is not predicted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DryRunVerdict {
    /// No rule would reject the change.
    Allowed,
    /// A rule's `reject` action would fire.
    Rejected {
        play_id: String,
        rule_name: String,
        /// The rule's own message, with its bindings resolved.
        message: String,
    },
    /// A rule could not be evaluated: its scope, a condition path or its
    /// rejection message did not resolve. The write would fail the same way,
    /// so this counts as a rejection.
    Unresolved {
        play_id: String,
        rule_name: String,
        reason: String,
    },
}

impl DryRunVerdict {
    /// Whether the change would go through as far as the rules are concerned.
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }
}

impl NodeService {
    /// Dispatch invariant rules matching `node`'s creation, inside `tx`.
    ///
    /// A no-op (returns `Ok(())` immediately) in three cases, all by design:
    /// - This service's writes skip invariant rules
    ///   (`WriteContext::skip_invariant_rules`, see
    ///   [`Self::skips_invariant_rules`]): the writer applies data whose rules
    ///   already ran where it was written, so its invariant effect (if any)
    ///   is already in it. Running this again here would be exactly the
    ///   re-execution ADR-060 §1 requires never happens on a receiving
    ///   device; the playbook engine repairs a violation after commit
    ///   instead (ADR-060 §7).
    /// - No lifecycle handle has been injected (`set_playbook_lifecycle` was
    ///   never called) — a bare `NodeService` built without a play engine,
    ///   e.g. most unit tests and standalone tools. No invariant rules can
    ///   exist without an engine to have activated them.
    /// - No active rule's trigger matches this node's creation.
    pub(crate) async fn dispatch_invariant_rules_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        node: &Node,
    ) -> Result<(), NodeServiceError> {
        let matched = self.invariant_rules_for_creation(&node.node_type);
        self.run_creation_invariant_rules_in_tx(tx, node, matched)
            .await
    }

    /// Run the creation rules of `created`, a node inserted on `tx` without
    /// dispatch, once the edges its create makes (a parent edge, collections,
    /// links) have landed on `tx`. The one place a create that writes edges
    /// runs its creation rules, so each such path inserts with
    /// [`Self::insert_node_in_tx`] and ends here.
    ///
    /// The node is read again on `tx` before the rules run: an edge's own
    /// invariant rules run as it lands and may have updated the node.
    pub(crate) async fn dispatch_creation_rules_after_edges_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        created: &Node,
    ) -> Result<(), NodeServiceError> {
        let matched = self.invariant_rules_for_creation(&created.node_type);
        if matched.is_empty() {
            return Ok(());
        }
        let node = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), &created.id)
            .await
            .map_err(NodeServiceError::from_store)?
            .ok_or_else(|| {
                NodeServiceError::invalid_update(format!(
                    "the node {} created in this write is gone before its rules ran",
                    created.id
                ))
            })?;
        self.run_creation_invariant_rules_in_tx(tx, &node, matched)
            .await
    }

    /// The invariant rules a creation of a `node_type` node must run, in
    /// dispatch order — the lookup half of
    /// [`Self::dispatch_invariant_rules_in_tx`], split out so a bulk create
    /// can resolve it once per distinct type rather than once per row.
    ///
    /// Empty in exactly the three no-op cases
    /// `dispatch_invariant_rules_in_tx` documents (invariants skipped, no
    /// lifecycle handle, no matching rule). Non-invariant rules are dropped
    /// here rather than left for `execute_matched_invariant_rules` to
    /// skip, so "empty" means "nothing to run" — a type carrying only
    /// reactive rules costs a bulk create nothing per row. Matching goes
    /// through `lookup_rules`, which fans out to `extends` ancestors
    /// (ADR-078), so a subtype matches a rule registered on its base.
    pub(crate) fn invariant_rules_for_creation(
        &self,
        node_type: &str,
    ) -> Vec<crate::playbook::types::OrderedRuleRef> {
        if self.skips_invariant_rules() {
            return Vec::new();
        }

        let Some(lifecycle) = self.playbook_lifecycle() else {
            return Vec::new();
        };

        let key = TriggerKey::NodeEvent {
            event: NodeEventType::NodeCreated,
            node_type: node_type.to_string(),
            property_key: None,
        };

        let lm = lifecycle.read().unwrap_or_else(|e| e.into_inner());
        lm.lookup_rules(std::slice::from_ref(&key))
            .into_iter()
            .filter(|rule_ref| rule_ref.rule.class == RuleClass::Invariant)
            .collect()
    }

    /// Run `matched` — [`Self::invariant_rules_for_creation`]'s result for
    /// `node`'s type — against `node`'s creation, inside `tx`. The execution
    /// half of [`Self::dispatch_invariant_rules_in_tx`]; a no-op for an empty
    /// `matched`.
    pub(crate) async fn run_creation_invariant_rules_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        node: &Node,
        matched: Vec<crate::playbook::types::OrderedRuleRef>,
    ) -> Result<(), NodeServiceError> {
        if matched.is_empty() {
            return Ok(());
        }

        let event = DomainEvent::NodeCreated {
            node_id: node.id.clone(),
            node_type: node.node_type.clone(),
        };

        self.execute_matched_invariant_rules(InvariantRun::Write(tx), node, &event, matched)
            .await
    }

    /// Dispatch invariant rules matching `node`'s update, inside `tx`. The
    /// `update_node` twin of [`Self::dispatch_invariant_rules_in_tx`] — same
    /// three no-op cases (invariants skipped, no lifecycle handle, no matching
    /// rule), same execution core (`execute_matched_invariant_rules`),
    /// different trigger matching: a `property_changed` event, not
    /// `node_created`, and `changed_properties` genuinely drives WHICH rules
    /// match, not just what a condition can read.
    ///
    /// `changed_properties` must already reflect the real pre/post diff (see
    /// `compute_property_changes`, called by the caller before this) — a
    /// diff with no field change matches nothing (mirrors
    /// `trigger_keys_for_event`, which ignores bookkeeping changes: a
    /// title/lifecycle-only update, or a play write that changed only its
    /// chain stamp, cannot match a `property_changed` trigger, exact or
    /// wildcard, and building keys for it would be wasted work). Reuses
    /// `playbook::lifecycle::trigger_keys_for_event` — the exact same
    /// exact-key/wildcard-key dual lookup the reactive engine's event
    /// subscriber already performs for a live `NodeUpdated` event — so save-
    /// and dispatch-time matching can never silently diverge into two
    /// different implementations of "which rules does this update match."
    pub(crate) async fn dispatch_invariant_rules_for_update_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        node: &Node,
        changed_properties: &[crate::db::events::PropertyChange],
    ) -> Result<(), NodeServiceError> {
        self.run_invariant_rules_for_update(InvariantRun::Write(tx), node, changed_properties)
            .await
    }

    /// Evaluate, without writing, the invariant rules an update of `existing`
    /// by `update` would run (ADR-094 §9).
    ///
    /// The proposed node is worked out by [`Self::prepare_update`], the steps
    /// the write itself takes, and the rules are matched and their conditions
    /// evaluated by the same loop a write runs
    /// ([`Self::execute_matched_invariant_rules`]) in its conditions-only
    /// mode. A rule sees what it sees on a write: the proposed node as the
    /// trigger node, a property-changed event carrying each stored value as
    /// old and each proposed value as new, and the committed graph for
    /// everything it reads beyond the trigger node (a write's rules read
    /// through the pool too, which does not see the open transaction).
    ///
    /// # Errors
    ///
    /// Whatever would fail the write before a rule runs: an empty update, a
    /// value the schema refuses, a retype that is not allowed.
    pub async fn dry_run_update(
        &self,
        existing: &Node,
        update: NodeUpdate,
    ) -> Result<DryRunVerdict, NodeServiceError> {
        if update.is_empty() {
            return Err(NodeServiceError::invalid_update(
                "Update contains no changes",
            ));
        }
        let prepared = self.prepare_update(None, existing, update).await?;
        let proposed = prepared.into_proposed_node(existing.version + 1);
        let changed_properties =
            compute_property_changes(&existing.properties, &proposed.properties);

        match self
            .run_invariant_rules_for_update(
                InvariantRun::ConditionsOnly,
                &proposed,
                &changed_properties,
            )
            .await
        {
            Ok(()) => Ok(DryRunVerdict::Allowed),
            Err(NodeServiceError::PlayRuleRejected {
                play_id,
                rule_name,
                message,
                ..
            }) => Ok(DryRunVerdict::Rejected {
                play_id,
                rule_name,
                message,
            }),
            Err(NodeServiceError::InvariantRuleFailed {
                play_id,
                rule_name,
                message,
            }) => Ok(DryRunVerdict::Unresolved {
                play_id,
                rule_name,
                reason: message,
            }),
            Err(e) => Err(e),
        }
    }

    /// The matching and execution an update's invariant rules go through,
    /// for a write and for a dry run alike.
    async fn run_invariant_rules_for_update(
        &self,
        run: InvariantRun<'_, '_>,
        node: &Node,
        changed_properties: &[crate::db::events::PropertyChange],
    ) -> Result<(), NodeServiceError> {
        if self.skips_invariant_rules() {
            return Ok(());
        }

        let Some(lifecycle) = self.playbook_lifecycle() else {
            return Ok(());
        };

        if changed_properties.iter().all(|pc| pc.is_bookkeeping()) {
            return Ok(());
        }

        let event = DomainEvent::NodeUpdated {
            node_id: node.id.clone(),
            node_type: node.node_type.clone(),
            node: node.clone(),
            changed_properties: changed_properties.to_vec(),
        };

        // `event` is always `NodeUpdated` here, which ignores the
        // relationship-source parameter — see `trigger_keys_for_event`'s doc.
        let keys = crate::playbook::lifecycle::trigger_keys_for_event(&event, None);
        let matched = {
            let lm = lifecycle.read().unwrap_or_else(|e| e.into_inner());
            lm.lookup_rules(&keys)
        };
        if matched.is_empty() {
            return Ok(());
        }

        self.execute_matched_invariant_rules(run, node, &event, matched)
            .await
    }

    /// Dispatch invariant rules matching a declared relationship's creation or
    /// removal, inside `tx`. The relationship twin of
    /// [`Self::dispatch_invariant_rules_in_tx`] — same three no-op cases, same
    /// execution core.
    ///
    /// `source` is the edge's forward source: a write made through an `in`
    /// declaration's name is stored, and dispatched, as the forward edge it
    /// mirrors, so a rule on the declaring type sees every change to its
    /// relationship whichever end declared it. `event` must be a
    /// `RelationshipCreated` or `RelationshipDeleted` — it selects which
    /// trigger matches, and supplies `trigger.relationship` to conditions.
    ///
    /// Called only for declared relationships. Built-ins (`has_child`,
    /// `member_of`, `mentions`) have write paths that never open a
    /// transaction — `move_node`, `append_child_edge`, `add_to_collection` —
    /// so dispatching from the one tx path they share with declared
    /// relationships would fire a rule for some of their writes and not
    /// others.
    pub(crate) async fn dispatch_invariant_rules_for_relationship_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        source: &Node,
        event: DomainEvent,
    ) -> Result<(), NodeServiceError> {
        if self.skips_invariant_rules() {
            return Ok(());
        }

        let Some(lifecycle) = self.playbook_lifecycle() else {
            return Ok(());
        };

        let rel_event = match &event {
            DomainEvent::RelationshipCreated { .. } => RelEventType::RelationshipAdded,
            DomainEvent::RelationshipDeleted { .. } => RelEventType::RelationshipRemoved,
            _ => return Ok(()),
        };
        let key =
            crate::playbook::lifecycle::relationship_trigger_key(rel_event, &source.node_type);

        let matched = {
            let lm = lifecycle.read().unwrap_or_else(|e| e.into_inner());
            lm.lookup_rules(std::slice::from_ref(&key))
        };
        if matched.is_empty() {
            return Ok(());
        }

        self.execute_matched_invariant_rules(InvariantRun::Write(tx), source, &event, matched)
            .await
    }

    /// Shared execution core for every synchronous invariant-rule dispatch
    /// path (today: [`Self::dispatch_invariant_rules_in_tx`] for
    /// `create_node`/`create_node_in_tx`; ADR-060 §2's `update_node` wiring
    /// reuses this identically). Filters `matched` down to `RuleClass::Invariant`
    /// rules, evaluates each one's conditions, and executes its actions inside
    /// `tx`. Rules already come back sorted by (play_id, rule_index) — the
    /// same stable order the reactive path uses (`lookup_rules`'s own doc).
    ///
    /// Keeping exactly one execution loop for every synchronous caller — rather
    /// than each caller re-implementing "evaluate conditions, run actions,
    /// interpret the result" — is deliberate: the reject-action
    /// distinction below (an `ActionError::Rejected` becomes
    /// `NodeServiceError::PlayRuleRejected`, everything else becomes
    /// `NodeServiceError::InvariantRuleFailed`) needs to hold identically for
    /// every trigger kind an invariant rule can run from, and a single shared
    /// implementation is what makes that true by construction instead of by
    /// convention.
    ///
    /// A dry run comes through here too ([`InvariantRun::ConditionsOnly`]),
    /// so which rules match, how their conditions are read and what a
    /// rejection reports are decided in one place for a write and for the
    /// prediction of one.
    pub(crate) async fn execute_matched_invariant_rules(
        &self,
        run: InvariantRun<'_, '_>,
        node: &Node,
        event: &DomainEvent,
        matched: Vec<crate::playbook::types::OrderedRuleRef>,
    ) -> Result<(), NodeServiceError> {
        // No rule fires on an archived node (ADR-087 §2), an invariant
        // included: the write that archives a node, and any later edit of
        // it, is not a play's to veto or repair.
        if !crate::governance::participates(node) {
            return Ok(());
        }

        for rule_ref in matched {
            if rule_ref.rule.class != RuleClass::Invariant {
                continue;
            }

            let scoped = Arc::new(self.clone());
            // Evaluate at the rule's registered scope (ADR-078), exactly as
            // the reactive engine does. A resolver failure fails the write
            // rather than evaluating the raw node: that read misses
            // inherited fields, and a missed field lets a reject rule allow
            // the very write it exists to veto.
            let cel_scope = crate::playbook::engine::PlaybookEngine::cel_scope_for(
                &scoped,
                &rule_ref.rule,
                node,
                None,
            )
            .await
            .map_err(|e| {
                NodeServiceError::invariant_rule_failed(
                    rule_ref.play_id.clone(),
                    rule_ref.rule.name.clone(),
                    format!("resolving the rule's evaluation scope failed: {e}"),
                )
            })?;
            let mut resolver = crate::playbook::graph_resolver::GraphResolver::new(scoped.clone())
                .with_reading_type(crate::playbook::engine::PlaybookEngine::reading_type(
                    &rule_ref.rule,
                    None,
                ));
            // A write's rules read the graph as the write will commit it: the
            // node and the links the same call has made so far.
            if let InvariantRun::Write(tx) = run {
                resolver = resolver.reading_through(tx.store_tx());
            }
            let condition_result = crate::playbook::cel::evaluate_conditions_at_scope(
                &rule_ref.rule.conditions,
                node,
                event,
                Some(&mut resolver),
                cel_scope.as_ref(),
            )
            .await;

            match condition_result {
                crate::playbook::cel::ConditionResult::Pass => {}
                crate::playbook::cel::ConditionResult::Fail { .. } => continue,
                // Fail closed, as for the scope failure above: an invariant
                // whose conditions can't be read must not be skipped as unmet.
                crate::playbook::cel::ConditionResult::Unresolved { reason } => {
                    return Err(NodeServiceError::invariant_rule_failed(
                        rule_ref.play_id.clone(),
                        rule_ref.rule.name.clone(),
                        format!("resolving the rule's condition paths failed: {reason}"),
                    ));
                }
            }

            // Invariant rules are non-chaining depth-1 by save-time
            // eligibility (`playbook::validation`), so they never chain into
            // each other inside this transaction. The write that triggered
            // them can still be a hop of a longer chain: a reactive rule's
            // action, or a sync repair (ADR-060 §7). Its depth is carried on
            // this service's execution context, and the invariant's writes
            // continue it (ADR-060 §5), so a cycle that passes through an
            // invariant rule still counts toward `MAX_CHAIN_DEPTH` instead
            // of restarting at 0 on every pass. A write with no play context
            // (a user's own edit) starts a fresh chain at 0. The depth is
            // capped rather than refused: an invariant is fail-closed, and a
            // hop at the cap stops the next reactive or repair hop.
            let execution_context = crate::db::events::PlaybookExecutionContext {
                originating_event_id: uuid::Uuid::new_v4().to_string(),
                depth: self.execution_context.as_ref().map_or(0, |ctx| {
                    ctx.depth
                        .saturating_add(1)
                        .min(crate::playbook::types::MAX_CHAIN_DEPTH)
                }),
                source_playbook_id: rule_ref.play_id.clone(),
            };

            let result = crate::playbook::actions::execute_actions_in_tx(
                &rule_ref.rule.actions,
                node,
                event,
                &scoped,
                run,
                execution_context,
            )
            .await;

            if let crate::playbook::actions::ActionResult::Failed(err) = result {
                // A `reject` action (ADR-060 §2) firing is a distinct
                // outcome from every other action failure: the rule did
                // exactly what it was authored to do, deliberately vetoing
                // this write, rather than malfunctioning. Surfaced as its own
                // error variant — modeled on `VersionConflict` — so a caller
                // (and eventually the frontend) can tell "your write was
                // rejected by a rule" apart from "a rule's action errored."
                if let crate::playbook::actions::ActionError::Rejected { message, .. } = &err {
                    return Err(NodeServiceError::play_rule_rejected(
                        node.id.clone(),
                        rule_ref.play_id.clone(),
                        rule_ref.rule.name.clone(),
                        message.clone(),
                    ));
                }
                return Err(NodeServiceError::invariant_rule_failed(
                    rule_ref.play_id.clone(),
                    rule_ref.rule.name.clone(),
                    err.to_string(),
                ));
            }
        }

        Ok(())
    }
}
