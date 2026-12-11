//! `SqliteStore` methods for the local-only conflict journal (ADR-068).
//! See `db::schema` for the table shape and
//! `services::node_service::conflicts` for the deterministic-id helper and
//! the `NodeService`-level detection call sites that use these methods.
use super::*;
use crate::models::conflict::{ConflictKind, ConflictRecord, ConflictStatus, Resolution};
use std::str::FromStr;

/// Where a merge leaves the survivor in the tree, decided before anything is
/// written. Both parents ignore an edge between the two nodes themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergePlan {
    /// The survivor's `has_child` parent before the merge.
    pub survivor_parent: Option<String>,
    /// The loser's `has_child` parent before the merge.
    pub loser_parent: Option<String>,
    /// Whether the survivor takes the loser's parent. When false and the
    /// loser has a parent, that parent edge is dropped.
    pub takes_loser_parent: bool,
}

/// What [`SqliteStore::merge_nodes_in_tx`] wrote, so the caller can announce
/// it after commit and close what the store cannot see.
#[derive(Debug, Clone)]
pub(crate) struct MergeWrite {
    /// Properties copied from the loser onto the survivor.
    pub properties_merged: u32,
    /// The loser's values the survivor overwrote, by key.
    pub superseded: Value,
    /// Each edge re-pointed from the loser to the survivor, as it was and as
    /// it is now. The row keeps its id and properties.
    pub repointed: Vec<RepointedEdge>,
    /// Each edge the merge deleted, as it was.
    pub dropped: Vec<RelationshipRecord>,
}

/// One edge a merge moved onto the survivor.
#[derive(Debug, Clone)]
pub(crate) struct RepointedEdge {
    pub before: RelationshipRecord,
    pub after: RelationshipRecord,
}

impl MergePlan {
    /// The survivor's parent after the merge; `None` means it is a root.
    pub fn resulting_parent(&self) -> Option<&str> {
        if self.takes_loser_parent {
            self.loser_parent.as_deref()
        } else {
            self.survivor_parent.as_deref()
        }
    }
}

impl SqliteStore {
    /// Upsert-by-derived-id: insert a new open record, or — if a record with
    /// this exact `id` already exists and is still `open` — bump its
    /// `occurrences`/`last_seen_at` in place. Never reopens a `resolved` or
    /// `dismissed` record (the `WHERE status = 'open'` guard on the `DO
    /// UPDATE` is what makes a re-detection of an already-decided conflict a
    /// no-op instead of resurrecting it — this is the dismiss-persistence
    /// property `_possible_duplicate` never had).
    ///
    /// `id` must already be the caller's deterministic id (see
    /// `services::node_service::conflicts::deterministic_conflict_id`) — this
    /// method does not compute it, so the same conflict always upserts the
    /// same row regardless of which of its (symmetric) participants is
    /// "new."
    ///
    /// A thin [`Self::with_transaction`] wrapper around
    /// [`Self::record_conflict_in_tx`] (ADR-069 §1a) — every caller today
    /// (`mark_collection_name_collision`, `detect_unique_field_collisions`)
    /// invokes this post-commit, outside any transaction of its own, by
    /// design (see those callers' doc comments), so wrapping here cannot
    /// deadlock on an already-held writer guard. A future caller that already
    /// holds an open `Tx` must call `record_conflict_in_tx` directly instead
    /// of this method, exactly as `resolve_conflict_in_tx` composes into
    /// `merge_nodes_in_tx`.
    pub async fn record_conflict(
        &self,
        id: &str,
        kind: ConflictKind,
        node_ids: &[String],
        detail: Value,
        detected_by: Option<&str>,
    ) -> Result<ConflictRecord> {
        let id_owned = id.to_string();
        let node_ids_owned = node_ids.to_vec();
        let detected_by_owned = detected_by.map(|s| s.to_string());

        self.with_transaction(move |tx| {
            Box::pin(async move {
                Self::record_conflict_in_tx(
                    tx,
                    &id_owned,
                    kind,
                    &node_ids_owned,
                    detail,
                    detected_by_owned.as_deref(),
                )
                .await
            })
        })
        .await?;

        self.get_conflict(id).await?.ok_or_else(|| {
            anyhow::anyhow!("conflict record '{}' missing immediately after upsert", id)
        })
    }

    /// `_in_tx` twin of [`Self::record_conflict`] (ADR-069) — the conflict
    /// upsert and every `conflict_participant` insert in one unit of work, so
    /// a failure partway through leaves neither a bare conflict row with no
    /// participants nor a partial participant set behind. Same upsert
    /// semantics, same conflict-id derivation (still the caller's job), same
    /// participant ordering (`node_ids` sorted first) as the pre-transaction
    /// version — only the atomicity changed.
    pub(crate) async fn record_conflict_in_tx(
        tx: &Tx<'_>,
        id: &str,
        kind: ConflictKind,
        node_ids: &[String],
        detail: Value,
        detected_by: Option<&str>,
    ) -> Result<()> {
        let mut sorted_ids = node_ids.to_vec();
        sorted_ids.sort();
        let node_ids_json =
            serde_json::to_string(&sorted_ids).context("Failed to serialize conflict node_ids")?;
        let detail_json =
            serde_json::to_string(&detail).context("Failed to serialize conflict detail")?;
        let now = Utc::now().to_rfc3339();

        tx.conn()
            .execute(
                "INSERT INTO conflict \
                 (id, kind, node_ids, detail, status, detected_at, detected_by, occurrences, last_seen_at) \
                 VALUES (?1, ?2, ?3, ?4, 'open', ?5, ?6, 1, ?5) \
                 ON CONFLICT(id) DO UPDATE SET \
                     occurrences = occurrences + 1, \
                     last_seen_at = excluded.last_seen_at \
                 WHERE conflict.status = 'open'",
                libsql::params![
                    id.to_string(),
                    kind.as_str().to_string(),
                    node_ids_json,
                    detail_json,
                    now.clone(),
                    detected_by.map(|s| s.to_string()),
                ],
            )
            .await
            .context("Failed to upsert conflict record")?;

        for node_id in &sorted_ids {
            tx.conn()
                .execute(
                    "INSERT OR IGNORE INTO conflict_participant (conflict_id, node_id) VALUES (?1, ?2)",
                    libsql::params![id.to_string(), node_id.clone()],
                )
                .await
                .context("Failed to upsert conflict_participant row")?;
        }

        Ok(())
    }

    /// Read a single conflict record by id, if it exists.
    pub async fn get_conflict(&self, id: &str) -> Result<Option<ConflictRecord>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT id, kind, node_ids, detail, status, detected_at, detected_by, \
                 occurrences, last_seen_at, resolved_at, resolution \
                 FROM conflict WHERE id = ?1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to query conflict by id")?;

        match rows.next().await? {
            Some(row) => Ok(Some(row_to_conflict_record(&row)?)),
            None => Ok(None),
        }
    }

    /// List conflict records, optionally filtered by status and/or kind, most
    /// recently detected first. `limit` caps the result count (no limit when
    /// `None`).
    pub async fn list_conflicts(
        &self,
        status: Option<ConflictStatus>,
        kind: Option<ConflictKind>,
        limit: Option<u32>,
    ) -> Result<Vec<ConflictRecord>> {
        let mut sql = String::from(
            "SELECT id, kind, node_ids, detail, status, detected_at, detected_by, \
             occurrences, last_seen_at, resolved_at, resolution FROM conflict WHERE 1=1",
        );
        let mut params: Vec<libsql::Value> = Vec::new();

        if let Some(status) = status {
            params.push(libsql::Value::Text(status.as_str().to_string()));
            sql.push_str(&format!(" AND status = ?{}", params.len()));
        }
        if let Some(kind) = kind {
            params.push(libsql::Value::Text(kind.as_str().to_string()));
            sql.push_str(&format!(" AND kind = ?{}", params.len()));
        }
        sql.push_str(" ORDER BY detected_at DESC");
        if let Some(limit) = limit {
            sql.push_str(&format!(" LIMIT {}", limit));
        }

        let mut rows = self
            .read()
            .await?
            .query(&sql, params)
            .await
            .context("Failed to list conflicts")?;

        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            records.push(row_to_conflict_record(&row)?);
        }
        Ok(records)
    }

    /// Every conflict record naming `node_id` as a participant, most recently
    /// detected first. Backed by `idx_conflict_participant_node` — an index
    /// hit, not a scan over `conflict.node_ids`' JSON, since this runs on
    /// every node render for the inline "is this node in an open conflict"
    /// indicator (conflict-journal-and-resolution.md §2.1).
    pub async fn conflicts_for_node(&self, node_id: &str) -> Result<Vec<ConflictRecord>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT c.id, c.kind, c.node_ids, c.detail, c.status, c.detected_at, \
                 c.detected_by, c.occurrences, c.last_seen_at, c.resolved_at, c.resolution \
                 FROM conflict c \
                 JOIN conflict_participant p ON p.conflict_id = c.id \
                 WHERE p.node_id = ?1 \
                 ORDER BY c.detected_at DESC",
                libsql::params![node_id.to_string()],
            )
            .await
            .context("Failed to query conflicts_for_node")?;

        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            records.push(row_to_conflict_record(&row)?);
        }
        Ok(records)
    }

    /// Apply a resolution to a conflict record: sets `status` to the
    /// resolution's terminal status (`Resolution::terminal_status`),
    /// `resolved_at` to now, and `resolution` to the resolution's JSON form.
    pub async fn resolve_conflict(
        &self,
        conflict_id: &str,
        resolution: Resolution,
    ) -> Result<ConflictRecord> {
        let status = resolution.terminal_status();
        let resolution_json = serde_json::to_string(&resolution)
            .context("Failed to serialize conflict resolution")?;
        let now = Utc::now().to_rfc3339();

        let affected = self
            .write()
            .await
            .execute(
                "UPDATE conflict SET status = ?1, resolved_at = ?2, resolution = ?3 WHERE id = ?4",
                libsql::params![
                    status.as_str().to_string(),
                    now,
                    resolution_json,
                    conflict_id.to_string(),
                ],
            )
            .await
            .context("Failed to resolve conflict")?;

        if affected == 0 {
            anyhow::bail!("conflict record '{}' not found", conflict_id);
        }

        self.get_conflict(conflict_id).await?.ok_or_else(|| {
            anyhow::anyhow!("conflict record '{}' missing after resolve", conflict_id)
        })
    }

    /// `_in_tx` twin of [`Self::resolve_conflict`] (ADR-069) — used by
    /// `merge_nodes` to close the conflict record in the same transaction as
    /// the merge's other writes.
    pub(crate) async fn resolve_conflict_in_tx(
        tx: &Tx<'_>,
        conflict_id: &str,
        resolution: &Resolution,
    ) -> Result<()> {
        let status = resolution.terminal_status();
        let resolution_json =
            serde_json::to_string(resolution).context("Failed to serialize conflict resolution")?;
        let now = Utc::now().to_rfc3339();

        let affected = tx
            .conn()
            .execute(
                "UPDATE conflict SET status = ?1, resolved_at = ?2, resolution = ?3 WHERE id = ?4",
                libsql::params![
                    status.as_str().to_string(),
                    now,
                    resolution_json,
                    conflict_id.to_string(),
                ],
            )
            .await
            .context("Failed to resolve conflict in tx")?;

        if affected == 0 {
            anyhow::bail!("conflict record '{}' not found", conflict_id);
        }
        Ok(())
    }

    /// Merge `loser` into `survivor` (conflict-journal-and-resolution.md
    /// §5.2), in one transaction:
    ///
    /// 0. **Tree invariants.** Checked before anything is written; a
    ///    violation refuses the whole merge with a typed
    ///    [`super::TreeInvariantViolation`], the same as `move_node` would.
    ///    The survivor is left with at most one `has_child` parent: its own if
    ///    it has one, otherwise the loser's (see step 2). If it ends up with a
    ///    parent, the merge is refused when it is a `collection`
    ///    (`CollectionNotRoot`) or when either side holds `member_of` and
    ///    the survivor's type may not hold membership under a parent
    ///    (`MemberOfNotRoot`, ADR-059 §2). It is also refused
    ///    (`Cycle`) when the survivor sits deeper than a direct
    ///    child in the loser's subtree: the loser's children would re-point
    ///    onto their own descendant. A direct parent/child pair merges fine,
    ///    because the edge between them becomes a self-edge.
    /// 1. **Property union.** Every property present on `loser` but absent on
    ///    `survivor` is copied. Where both hold a value, `survivor` wins and
    ///    the loser's value is captured into the returned `superseded` map —
    ///    merge never silently discards a user value.
    /// 2. **Edge re-pointing.** Every `relationship` row with `in_node` or
    ///    `out_node` = `loser` is re-pointed to `survivor`. A re-point that
    ///    would collide with an existing survivor edge on the
    ///    `(in_node, out_node, relationship_type)` unique constraint is
    ///    dropped, not inserted — counted, never an error. A self-edge
    ///    produced by re-pointing (loser→survivor becoming survivor→survivor)
    ///    is dropped too, except an author link (`created_by`, `modified_by`):
    ///    a node the loser person authored was authored by the survivor, even
    ///    when that node is the survivor itself. The loser's own author link
    ///    is dropped when the survivor has one of that kind, since a node has
    ///    at most one of each. A re-point is an endpoint `UPDATE`, not a
    ///    delete-and-reinsert, so the row keeps its id and properties, except
    ///    that each of the loser's children takes a new `order` key after the
    ///    survivor's own children, in the loser's order (see
    ///    `merged_child_orders_in_tx`).
    ///
    ///    `has_child` keeps the tree single-parent. The loser's children
    ///    always re-point and join the survivor's tree. The loser's own parent
    ///    edge re-points only when the survivor is otherwise a root and that
    ///    parent lies outside the survivor's subtree. Otherwise the edge is
    ///    dropped and counted, and the survivor keeps its own position (a
    ///    parent inside its own subtree would close a cycle). `member_of`
    ///    re-points as usual:
    ///    step 0 has already refused any merge where it would land on a node
    ///    with a parent.
    ///
    ///    This step is schema-blind — it re-points every edge unconditionally
    ///    and has no notion of a declared relationship's `cardinality`/
    ///    `reverse_cardinality` (that knowledge lives in `NodeService`'s
    ///    schema resolution, not the store). A re-point can therefore leave
    ///    the survivor with two live edges where a declared relationship
    ///    allows at most one — e.g. survivor and loser each held their own
    ///    compliant `cardinality: One` edge toward different targets before
    ///    the merge. The caller, [`crate::services::NodeService::merge_nodes`],
    ///    closes that gap immediately afterward, in the same transaction, via
    ///    `NodeService::enforce_cardinality_after_merge_in_tx` — using the
    ///    returned `repointed_edges` below to know which edges to re-check.
    /// 3. **Archive the loser** — `lifecycle_status = 'archived'`. NOT a
    ///    literal ADR-068 "deleted" tombstone: this codebase has no such
    ///    lifecycle value (`LIFECYCLE_STATUSES` is `["active", "archived"]`,
    ///    enforced by `validate_lifecycle_status`), and introducing a new
    ///    local state would invent a third lifecycle value where the existing
    ///    `archived` state already fully satisfies the requirement (excluded
    ///    from every `active`-scoped detection query, nothing destroyed, fully
    ///    reversible). NOT `delete_subtree_atomic` — that cascades over
    ///    `has_child` descendants, which step 2 has already re-pointed away;
    ///    any it missed would be destroyed outright.
    /// 4. Caller closes the conflict record (if any) via
    ///    [`Self::resolve_conflict_in_tx`] with a `Resolution::Merge`.
    ///
    /// Returns a [`MergeWrite`]: every edge this step re-pointed, before and
    /// after, and every edge it dropped (its own self-edge, author-link,
    /// parent-edge and unique-constraint drops, not anything the caller's
    /// cardinality pass may additionally evict). The store emits no events;
    /// the caller announces these after commit.
    pub(crate) async fn merge_nodes_in_tx(
        tx: &Tx<'_>,
        survivor_id: &str,
        loser_id: &str,
    ) -> Result<MergeWrite> {
        let conn = tx.conn();

        let (survivor, loser) = Self::read_merge_pair_in_tx(tx, survivor_id, loser_id).await?;

        // --- Step 0: tree invariants, checked before anything is written ---
        let MergePlan {
            takes_loser_parent, ..
        } = Self::plan_merge_in_tx(tx, &survivor, loser_id).await?;

        // --- Step 1: property union, survivor wins ties ---
        //
        // Node properties are namespaced by type (`properties.<node_type>.<field>`,
        // e.g. `properties.person.email` — see `models/core_schemas.rs`), so a
        // union at the top level would only ever compare the single
        // `node_type` key itself (present on both sides whenever the two
        // nodes share a type, which is the case merge exists for) and never
        // reach the actual fields. Union one level deeper, inside the shared
        // `node_type` namespace object, and fall back to a top-level union
        // for any additional non-namespaced keys (e.g. `_seed`).
        let mut merged_properties = survivor.properties.clone();
        let mut superseded = serde_json::Map::new();
        let mut properties_merged: u32 = 0;
        let mut unioned: std::collections::HashSet<String> = std::collections::HashSet::new();

        fn union_object(
            merged: &mut serde_json::Map<String, Value>,
            loser: &serde_json::Map<String, Value>,
            superseded: &mut serde_json::Map<String, Value>,
            properties_merged: &mut u32,
        ) {
            for (key, loser_value) in loser {
                match merged.get(key) {
                    None => {
                        merged.insert(key.clone(), loser_value.clone());
                        *properties_merged += 1;
                    }
                    Some(survivor_value) if survivor_value != loser_value => {
                        // Survivor wins; snapshot what it overwrote.
                        superseded.insert(key.clone(), loser_value.clone());
                    }
                    Some(_) => {
                        // Identical value on both sides — nothing to merge or supersede.
                    }
                }
            }
        }

        if let (Some(merged_obj), Some(loser_obj)) = (
            merged_properties.as_object_mut(),
            loser.properties.as_object(),
        ) {
            // The shared type namespaces, e.g. `person` — where the real
            // per-field data lives when both nodes are the same type. A
            // subtype keeps each inherited field in the bucket of the
            // ancestor that declares it (ADR-078), so every bucket in the
            // type's `extends` chain is unioned, not just the node's own.
            if survivor.node_type == loser.node_type {
                let mut buckets = Self::type_chain_in_tx(tx, &loser.node_type).await?;
                if !buckets.contains(&loser.node_type) {
                    buckets.push(loser.node_type.clone());
                }
                for bucket in &buckets {
                    if let Some(loser_ns) = loser_obj.get(bucket).and_then(|v| v.as_object()) {
                        let merged_ns = match merged_obj
                            .entry(bucket.clone())
                            .or_insert_with(|| Value::Object(serde_json::Map::new()))
                            .as_object_mut()
                        {
                            Some(ns) => ns,
                            // The survivor holds a non-object under this key:
                            // leave it to the whole-value comparison below.
                            None => continue,
                        };
                        union_object(merged_ns, loser_ns, &mut superseded, &mut properties_merged);
                        unioned.insert(bucket.clone());
                    }
                }
            }

            // Any remaining top-level keys outside the type namespace
            // (`_seed`, a future non-namespaced bookkeeping key, …).
            for (key, loser_value) in loser_obj {
                if unioned.contains(key) {
                    continue; // already unioned one level deeper, above
                }
                match merged_obj.get(key) {
                    None => {
                        merged_obj.insert(key.clone(), loser_value.clone());
                        properties_merged += 1;
                    }
                    Some(survivor_value) if survivor_value != loser_value => {
                        superseded.insert(key.clone(), loser_value.clone());
                    }
                    Some(_) => {}
                }
            }
        }

        if properties_merged > 0 {
            let props_json = serde_json::to_string(&merged_properties)
                .context("Failed to serialize merged properties")?;
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE node SET properties = ?1, version = version + 1, modified_at = ?2 WHERE id = ?3",
                libsql::params![props_json, now, survivor_id.to_string()],
            )
            .await
            .context("Failed to write merged properties onto survivor")?;
        }

        // --- Step 2: re-point every edge touching the loser ---
        let mut edge_rows = conn
            .query(
                "SELECT id, in_node, out_node, relationship_type, properties \
                 FROM relationship WHERE in_node = ?1 OR out_node = ?1",
                libsql::params![loser_id.to_string()],
            )
            .await
            .context("Failed to read loser's relationship edges")?;
        let mut edges = Vec::new();
        while let Some(row) = edge_rows.next().await? {
            edges.push(Self::row_to_relationship(&row)?);
        }

        let appended_orders =
            Self::merged_child_orders_in_tx(tx, survivor_id, loser_id, &edges).await?;

        let mut repointed: Vec<RepointedEdge> = Vec::new();
        let mut dropped: Vec<RelationshipRecord> = Vec::new();
        let now = Utc::now().to_rfc3339();

        for edge in edges {
            let new_in = if edge.in_node == loser_id {
                survivor_id
            } else {
                edge.in_node.as_str()
            };
            let new_out = if edge.out_node == loser_id {
                survivor_id
            } else {
                edge.out_node.as_str()
            };

            let is_author_link =
                crate::models::schema::is_author_relationship(&edge.relationship_type);

            // A node has at most one creator and one last modifier. The
            // loser's own author link moves to the survivor only when the
            // survivor has none of that kind; otherwise the survivor keeps
            // its own.
            if is_author_link && edge.in_node == loser_id {
                let mut survivor_has_one = conn
                    .query(
                        "SELECT 1 FROM relationship \
                         WHERE in_node = ?1 AND relationship_type = ?2 LIMIT 1",
                        libsql::params![survivor_id.to_string(), edge.relationship_type.clone()],
                    )
                    .await
                    .context("Failed to read the survivor's author link")?;
                if survivor_has_one.next().await?.is_some() {
                    conn.execute(
                        "DELETE FROM relationship WHERE id = ?1",
                        libsql::params![edge.id.clone()],
                    )
                    .await
                    .context("Failed to drop the loser's author link")?;
                    dropped.push(edge);
                    continue;
                }
            }

            // Re-pointing both endpoints to the survivor produces a self-edge
            // (loser→survivor becoming survivor→survivor) — drop it. An author
            // link is kept: when the loser person created the survivor's own
            // node, the merged person created it.
            if new_in == new_out && !is_author_link {
                conn.execute(
                    "DELETE FROM relationship WHERE id = ?1",
                    libsql::params![edge.id.clone()],
                )
                .await
                .context("Failed to drop self-edge produced by merge re-point")?;
                dropped.push(edge);
                continue;
            }

            // The loser's own parent edge, when the survivor does not take it
            // (step 0): the survivor already has a parent, or that parent is
            // inside the survivor's own subtree.
            if edge.relationship_type == "has_child"
                && edge.out_node == loser_id
                && !takes_loser_parent
            {
                conn.execute(
                    "DELETE FROM relationship WHERE id = ?1",
                    libsql::params![edge.id.clone()],
                )
                .await
                .context("Failed to drop the loser's parent edge")?;
                dropped.push(edge);
                continue;
            }

            // Would the re-pointed edge collide with one the survivor
            // already has? `(in_node, out_node, relationship_type)` is
            // unique — drop rather than error, per spec.
            let mut collision_rows = conn
                .query(
                    "SELECT 1 FROM relationship \
                     WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3 AND id != ?4 \
                     LIMIT 1",
                    libsql::params![
                        new_in.to_string(),
                        new_out.to_string(),
                        edge.relationship_type.clone(),
                        edge.id.clone()
                    ],
                )
                .await
                .context("Failed to check for a re-pointed edge collision")?;
            if collision_rows.next().await?.is_some() {
                conn.execute(
                    "DELETE FROM relationship WHERE id = ?1",
                    libsql::params![edge.id.clone()],
                )
                .await
                .context("Failed to drop edge colliding with an existing survivor edge")?;
                dropped.push(edge);
                continue;
            }

            let mut properties = edge.properties.clone();
            if let (Some(order), Some(props)) =
                (appended_orders.get(&edge.id), properties.as_object_mut())
            {
                props.insert("order".to_string(), serde_json::json!(order));
            }
            let props_json = serde_json::to_string(&properties)
                .context("Failed to serialize re-pointed edge properties")?;
            conn.execute(
                "UPDATE relationship SET in_node = ?1, out_node = ?2, properties = ?3, version = version + 1, modified_at = ?4 WHERE id = ?5",
                libsql::params![
                    new_in.to_string(),
                    new_out.to_string(),
                    props_json,
                    now.clone(),
                    edge.id.clone()
                ],
            )
            .await
            .context("Failed to re-point relationship edge during merge")?;
            let after = RelationshipRecord {
                in_node: new_in.to_string(),
                out_node: new_out.to_string(),
                properties,
                ..edge.clone()
            };
            repointed.push(RepointedEdge {
                before: edge,
                after,
            });
        }

        // --- Step 3: archive the loser (see doc comment above for why
        // "archived" and not a literal "deleted" tombstone) ---
        conn.execute(
            "UPDATE node SET lifecycle_status = ?1, version = version + 1, modified_at = ?2 WHERE id = ?3",
            libsql::params![crate::governance::ARCHIVED, now, loser_id.to_string()],
        )
        .await
        .context("Failed to archive the merge loser")?;
        Self::leave_vector_index_if_archiving(conn, loser_id, Some(crate::governance::ARCHIVED))
            .await?;

        Ok(MergeWrite {
            properties_merged,
            superseded: Value::Object(superseded),
            repointed,
            dropped,
        })
    }

    /// The order key each of the loser's children takes under the survivor,
    /// by edge id: after the survivor's own last child, in the loser's order.
    /// Keeping the loser's keys would tie them with the survivor's children's
    /// keys, and children with equal keys have no stored order.
    async fn merged_child_orders_in_tx(
        tx: &Tx<'_>,
        survivor_id: &str,
        loser_id: &str,
        loser_edges: &[RelationshipRecord],
    ) -> Result<HashMap<String, f64>> {
        // A survivor that is the loser's direct child is not one of its
        // children here: that edge becomes a self-edge and is dropped.
        let mut children: Vec<&RelationshipRecord> = loser_edges
            .iter()
            .filter(|edge| {
                edge.relationship_type == "has_child"
                    && edge.in_node == loser_id
                    && edge.out_node != survivor_id
            })
            .collect();
        if children.is_empty() {
            return Ok(HashMap::new());
        }
        children.sort_by(|a, b| a.order().total_cmp(&b.order()).then(a.id.cmp(&b.id)));

        let mut rows = tx
            .conn()
            .query(
                "SELECT json_extract(properties, '$.order') FROM relationship \
                 WHERE in_node = ?1 AND relationship_type = 'has_child' AND out_node != ?2 \
                 ORDER BY json_extract(properties, '$.order') DESC LIMIT 1",
                libsql::params![survivor_id.to_string(), loser_id.to_string()],
            )
            .await
            .context("Failed to read the survivor's last child order")?;
        let mut last = match rows.next().await? {
            Some(row) => Some(edge_order(&row, 0)?.unwrap_or(0.0)),
            None => None,
        };

        let mut orders = HashMap::new();
        for edge in children {
            let order = FractionalOrderCalculator::calculate_order(last, None);
            orders.insert(edge.id.clone(), order);
            last = Some(order);
        }
        Ok(orders)
    }

    /// Step 0 of [`Self::merge_nodes_in_tx`] on its own: where merging
    /// `loser_id` into `survivor_id` would leave the survivor, or the tree
    /// invariant the merge would break. Writes nothing.
    pub(crate) async fn preview_merge_in_tx(
        tx: &Tx<'_>,
        survivor_id: &str,
        loser_id: &str,
    ) -> Result<MergePlan> {
        let (survivor, _) = Self::read_merge_pair_in_tx(tx, survivor_id, loser_id).await?;
        Self::plan_merge_in_tx(tx, &survivor, loser_id).await
    }

    /// Read both sides of a merge, refusing when either is missing.
    async fn read_merge_pair_in_tx(
        tx: &Tx<'_>,
        survivor_id: &str,
        loser_id: &str,
    ) -> Result<(Node, Node)> {
        let conn = tx.conn();
        let mut survivor_rows = conn
            .query(
                "SELECT * FROM node WHERE id = ?1",
                libsql::params![survivor_id.to_string()],
            )
            .await
            .context("Failed to read survivor node")?;
        let survivor = survivor_rows
            .next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("survivor node '{}' not found", survivor_id))
            .and_then(|row| Self::row_to_node(&row))?;

        let mut loser_rows = conn
            .query(
                "SELECT * FROM node WHERE id = ?1",
                libsql::params![loser_id.to_string()],
            )
            .await
            .context("Failed to read loser node")?;
        let loser = loser_rows
            .next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("loser node '{}' not found", loser_id))
            .and_then(|row| Self::row_to_node(&row))?;
        Ok((survivor, loser))
    }

    /// Where the merge would leave the survivor in the tree, or the tree
    /// invariant it would break (step 0 of [`Self::merge_nodes_in_tx`]).
    /// Writes nothing, so it also serves as a preview of the merge.
    pub(crate) async fn plan_merge_in_tx(
        tx: &Tx<'_>,
        survivor: &Node,
        loser_id: &str,
    ) -> Result<MergePlan> {
        let survivor_id = survivor.id.as_str();
        // Each side's `has_child` parent, ignoring an edge between the two
        // nodes themselves: that edge becomes a self-edge and is dropped.
        let survivor_parent = Self::get_parent_id_in_tx(tx, survivor_id)
            .await?
            .filter(|p| p != loser_id);
        let loser_parent = Self::get_parent_id_in_tx(tx, loser_id)
            .await?
            .filter(|p| p != survivor_id);
        // Re-pointing the loser's children onto the survivor closes a cycle
        // when the survivor sits below one of them.
        if let Some(survivor_parent) = survivor_parent.as_deref() {
            if Self::is_ancestor_in_tx(tx, loser_id, survivor_parent).await? {
                return Err(anyhow::Error::new(super::TreeInvariantViolation::cycle(
                    survivor_id,
                    loser_id,
                    format!(
                        "survivor '{}' sits inside the subtree of '{}', so merging would make the survivor its own ancestor. Move the survivor out of that subtree first.",
                        survivor_id, loser_id
                    ),
                )));
            }
        }
        // The survivor keeps its own position. The loser's parent edge is
        // re-pointed only onto a survivor that would otherwise be a root, and
        // only when that parent is outside the survivor's subtree; taking a
        // parent from its own subtree would close a cycle.
        let takes_loser_parent = match (&survivor_parent, &loser_parent) {
            (None, Some(loser_parent)) => {
                !Self::is_ancestor_in_tx(tx, survivor_id, loser_parent).await?
            }
            _ => false,
        };
        let parent_after = match (&survivor_parent, &loser_parent) {
            (Some(parent), _) => Some(parent.as_str()),
            (None, Some(parent)) if takes_loser_parent => Some(parent.as_str()),
            _ => None,
        };
        // The structural rules (ADR-089) must hold where the merge leaves
        // the survivor: under the parent it ends up with, and over the
        // loser's children it takes on.
        if let Some(parent_after) = parent_after {
            Self::assert_has_child_edges_allowed_in_tx(tx, &[(parent_after, survivor_id)]).await?;
        }
        Self::assert_may_adopt_children_in_tx(tx, survivor_id, loser_id).await?;

        if parent_after.is_some() {
            // A person's membership says who belongs to a collection, not
            // where content is filed, so a person (or a subtype of one) may
            // hold it below a parent.
            if !Self::type_is_a_in_tx(tx, &survivor.node_type, crate::models::CoreNodeType::Person)
                .await?
            {
                // Name the node that holds the membership, so the refusal
                // points at the membership the user has to remove. When both
                // do, the survivor is named first; a retry names the loser.
                let survivor_memberships =
                    Self::member_of_targets_in_tx(tx, &[survivor_id]).await?;
                let (holder, memberships) = if survivor_memberships.is_empty() {
                    (
                        loser_id,
                        Self::member_of_targets_in_tx(tx, &[loser_id]).await?,
                    )
                } else {
                    (survivor_id, survivor_memberships)
                };
                if !memberships.is_empty() {
                    let detail = format!(
                        "merging '{}' into '{}' would leave the merged node holding collection membership ({}) of '{}' while it has a parent — only root nodes may hold collection membership (ADR-059 §2). Remove '{}' from the collection(s) first, or move the merged node to the root.",
                        loser_id,
                        survivor_id,
                        memberships.join(", "),
                        holder,
                        holder
                    );
                    return Err(anyhow::Error::new(
                        super::TreeInvariantViolation::member_of_not_root(
                            holder,
                            memberships,
                            detail,
                        ),
                    ));
                }
            }
        }

        Ok(MergePlan {
            survivor_parent,
            loser_parent,
            takes_loser_parent,
        })
    }

    /// The collections any of `member_ids` is filed into (`member_of`
    /// targets), deduplicated. Read through `tx` so the merge checks its own
    /// view of the edges.
    async fn member_of_targets_in_tx(tx: &Tx<'_>, member_ids: &[&str]) -> Result<Vec<String>> {
        let placeholders: Vec<String> = (1..=member_ids.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "SELECT DISTINCT out_node FROM relationship \
             WHERE relationship_type = 'member_of' AND in_node IN ({}) ORDER BY out_node",
            placeholders.join(", ")
        );
        let params: Vec<libsql::Value> = member_ids
            .iter()
            .map(|id| libsql::Value::Text(id.to_string()))
            .collect();
        let mut rows = tx
            .conn()
            .query(&sql, params)
            .await
            .context("Failed to read collection memberships")?;
        let mut targets = Vec::new();
        while let Some(row) = rows.next().await? {
            targets.push(row.get::<String>(0)?);
        }
        Ok(targets)
    }

    /// Whether `ancestor_id` is `node_id` or one of its `has_child`
    /// ancestors. Walks up the parent chain, so the cost is the node's depth,
    /// not the size of any subtree.
    async fn is_ancestor_in_tx(tx: &Tx<'_>, ancestor_id: &str, node_id: &str) -> Result<bool> {
        let mut rows = tx
            .conn()
            .query(
                IS_ANCESTOR_SQL,
                libsql::params![ancestor_id.to_string(), node_id.to_string()],
            )
            .await
            .context("Failed to walk the parent chain")?;
        Ok(rows.next().await?.is_some())
    }
}

/// Walks `has_child` edges upward from `?2` to check whether `?1` is an
/// ancestor. `CROSS JOIN` keeps the frontier outside so each step probes
/// `idx_rel_out` instead of scanning `idx_rel_type`.
const IS_ANCESTOR_SQL: &str = r#"WITH RECURSIVE up(node_id) AS (
    SELECT ?2
    UNION
    SELECT r.in_node FROM up u
    CROSS JOIN relationship r
      ON r.out_node = u.node_id AND r.relationship_type = 'has_child'
)
SELECT 1 FROM up WHERE node_id = ?1 LIMIT 1"#;

fn row_to_conflict_record(row: &libsql::Row) -> Result<ConflictRecord> {
    let id: String = row.get(0)?;
    let kind_str: String = row.get(1)?;
    let node_ids_json: String = row.get(2)?;
    let detail_json: String = row.get(3)?;
    let status_str: String = row.get(4)?;
    let detected_at: String = row.get(5)?;
    let detected_by: Option<String> = row.get(6)?;
    let occurrences: i64 = row.get(7)?;
    let last_seen_at: String = row.get(8)?;
    let resolved_at: Option<String> = row.get(9)?;
    let resolution_json: Option<String> = row.get(10)?;

    Ok(ConflictRecord {
        id,
        kind: ConflictKind::from_str(&kind_str)
            .map_err(|e| anyhow::anyhow!("corrupt conflict.kind: {}", e))?,
        node_ids: serde_json::from_str(&node_ids_json)
            .context("Failed to deserialize conflict.node_ids")?,
        detail: serde_json::from_str(&detail_json)
            .context("Failed to deserialize conflict.detail")?,
        status: ConflictStatus::from_str(&status_str)
            .map_err(|e| anyhow::anyhow!("corrupt conflict.status: {}", e))?,
        detected_at,
        detected_by,
        occurrences,
        last_seen_at,
        resolved_at,
        resolution: resolution_json
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .context("Failed to deserialize conflict.resolution")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn test_store() -> (SqliteStore, TempDir, std::path::PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let store = SqliteStore::new(db_path.clone()).await.unwrap();
        (store, temp_dir, db_path)
    }

    /// A second, independent connection to the SAME sqlite file — used only to
    /// inject a fault `record_conflict`'s own write must trip over, the same
    /// "force it through the public API" approach
    /// `update_node_transaction_test.rs` uses for `update_node`. A plain
    /// UNIQUE/CHECK constraint on `conflict_participant` won't do here: that
    /// insert is `INSERT OR IGNORE`, and SQLite's IGNORE resolution silently
    /// skips exactly those constraint families instead of raising — so the
    /// fault is a `BEFORE INSERT` trigger that explicitly `RAISE(ABORT, ...)`s
    /// for one poison node id, which is not something `OR IGNORE` suppresses.
    async fn open_raw(db_path: &std::path::Path) -> libsql::Connection {
        crate::db::ensure_sqlite_vec_registered().await;
        let database = libsql::Builder::new_local(db_path)
            .build()
            .await
            .expect("build libsql database");
        database.connect().expect("connect")
    }

    #[tokio::test]
    async fn record_conflict_writes_all_participants_and_conflicts_for_node_finds_each() {
        let (store, _tmp, _path) = test_store().await;

        let node_ids = vec![
            "node-a".to_string(),
            "node-b".to_string(),
            "node-c".to_string(),
        ];
        let detail = serde_json::json!({ "field": "email" });

        let record = store
            .record_conflict(
                "test-conflict-happy-path",
                ConflictKind::UniqueFieldCollision,
                &node_ids,
                detail,
                Some("device-1"),
            )
            .await
            .unwrap();

        assert_eq!(record.id, "test-conflict-happy-path");
        assert_eq!(record.status, ConflictStatus::Open);
        assert_eq!(record.occurrences, 1);
        assert_eq!(record.node_ids, node_ids);

        for node_id in &node_ids {
            let found = store.conflicts_for_node(node_id).await.unwrap();
            assert_eq!(
                found.len(),
                1,
                "conflicts_for_node must find the conflict for participant '{node_id}'"
            );
            assert_eq!(found[0].id, "test-conflict-happy-path");
        }
    }

    /// The bug this file's `record_conflict`/`record_conflict_in_tx` split
    /// fixes: before the transaction wrap, the `conflict` upsert would already
    /// have autocommitted by the time a later `conflict_participant` insert
    /// failed, leaving an orphaned conflict row `conflicts_for_node` could
    /// never find (it joins through `conflict_participant`). Forces the
    /// failure on the THIRD of three participants (sorted order puts
    /// "node-a"/"node-z" before "poison"), so the first two participant
    /// inserts have already run in the same transaction when the failure
    /// hits — exactly the "partway through" scenario the issue describes.
    #[tokio::test]
    async fn record_conflict_failure_partway_through_leaves_no_conflict_row_behind() {
        let (store, _tmp, db_path) = test_store().await;

        let raw = open_raw(&db_path).await;
        raw.execute(
            "CREATE TRIGGER poison_participant_insert \
             BEFORE INSERT ON conflict_participant \
             WHEN NEW.node_id = 'poison' \
             BEGIN \
                 SELECT RAISE(ABORT, 'injected failure for atomicity test'); \
             END",
            (),
        )
        .await
        .expect("create poison trigger");
        drop(raw);

        let node_ids = vec![
            "node-a".to_string(),
            "poison".to_string(),
            "node-z".to_string(),
        ];
        let detail = serde_json::json!({ "field": "email" });

        let result = store
            .record_conflict(
                "test-conflict-atomic",
                ConflictKind::UniqueFieldCollision,
                &node_ids,
                detail,
                None,
            )
            .await;

        assert!(
            result.is_err(),
            "record_conflict must fail outright when a participant insert errors"
        );

        let after = store.get_conflict("test-conflict-atomic").await.unwrap();
        assert!(
            after.is_none(),
            "a failure partway through participant inserts must leave NO conflict row behind"
        );

        for node_id in &node_ids {
            let found = store.conflicts_for_node(node_id).await.unwrap();
            assert!(
                found.is_empty(),
                "no conflict_participant rows may survive a rolled-back record_conflict, but found some for '{node_id}'"
            );
        }
    }

    #[tokio::test]
    async fn is_ancestor_walk_does_not_scan_idx_rel_type() {
        let (store, _tmp, _db_path) = test_store().await;
        let mut rows = store
            .read()
            .await
            .unwrap()
            .query(
                &format!("EXPLAIN QUERY PLAN {IS_ANCESTOR_SQL}"),
                libsql::params!["a".to_string(), "b".to_string()],
            )
            .await
            .unwrap();
        let mut detail = String::new();
        while let Some(row) = rows.next().await.unwrap() {
            let d: String = row.get(3).unwrap();
            detail.push_str(&d);
            detail.push(' ');
        }
        assert!(
            detail.contains("idx_rel_out"),
            "IS_ANCESTOR_SQL must probe idx_rel_out; plan was: {detail}"
        );
        assert!(
            !detail.contains("idx_rel_type"),
            "IS_ANCESTOR_SQL must not scan idx_rel_type; plan was: {detail}"
        );
    }
}
