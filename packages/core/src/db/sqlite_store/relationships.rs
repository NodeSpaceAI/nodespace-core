//! `SqliteStore` methods — relationships concern (split from the god-object per ADR-053 prep).
use super::*;
use crate::models::schema::{
    SchemaRelationship, BUILTIN_RELATIONSHIPS, BUILTIN_RELATIONSHIP_NAMES, EXTENDS_RELATIONSHIP,
};

/// Recursive collection-member query: walks `member_of` edges downward from
/// `?1` across sub-collections and returns every distinct member id.
/// `CROSS JOIN` keeps `coll_subtree` outside in both the recursive step and
/// the outer member lookup so each step probes `idx_rel_out` instead of
/// scanning `idx_rel_type`.
fn collection_members_recursive_sql(include_archived: bool) -> String {
    let governed_sub = SqliteStore::and_default_query_conditions("n", include_archived);
    let governed_member = SqliteStore::and_default_query_conditions("m", include_archived);
    format!(
        r#"WITH RECURSIVE coll_subtree(node_id, depth) AS (
    SELECT ?1, 0
    UNION ALL
    SELECT r.in_node, cs.depth + 1 FROM coll_subtree cs
    CROSS JOIN relationship r
      ON r.out_node = cs.node_id AND r.relationship_type = 'member_of'
    CROSS JOIN node n ON n.id = r.in_node AND {}{governed_sub}
    WHERE cs.depth < 100
)
SELECT DISTINCT r.in_node FROM coll_subtree cs
CROSS JOIN relationship r
  ON r.out_node = cs.node_id AND r.relationship_type = 'member_of'
CROSS JOIN node m ON m.id = r.in_node
WHERE 1=1{governed_member}"#,
        crate::db::schema::is_a_sql("n.node_type", &[crate::models::CoreNodeType::Collection])
    )
}

/// The recursive `extends` closure query, for a given endpoint direction.
///
/// **`INDEXED BY` is load-bearing, not decoration.** This is the same hazard
/// [`mention_containers_query`] documents: left to its own planning, SQLite
/// picks `idx_rel_type (relationship_type)` as the driving index for the
/// recursive step and scans every edge of that type per level, rather than
/// using `idx_rel_out`/`idx_rel_in`'s `(endpoint, relationship_type)`
/// composite to look up only the frontier's edges — the difference measured
/// at 8ms vs 393ms there.
///
/// That query solves it with a scalar correlated subquery, which works
/// because a `has_child` step has exactly one parent. A subtype step fans out
/// (a parent may be extended by many schemas), so it has to return a set,
/// which a scalar subquery cannot express — and rewriting the join with the
/// CTE first does *not* help, since SQLite reorders joins freely. `INDEXED
/// BY` is what actually pins it, verified by
/// `extends_closure_query_drives_off_the_endpoint_index` in this file's
/// `mod tests`, which binds this exact text. Do not remove the hint.
///
/// `UNION` (not `UNION ALL`) terminates a cycle by discarding the repeat, so
/// a corrupt edge set yields a finite result rather than looping to the depth
/// cap.
///
/// Extracted as a function so the query-plan test binds the production text
/// rather than a copy that can drift out of sync.
///
/// Takes the whole [`ExtendsDirection`] rather than loose column names. The
/// endpoint columns and the index to pin are three facts about one direction,
/// and they are named together in [`ExtendsDirection::columns`] rather than
/// the index being derived from the column string: `INDEXED BY` against a
/// *wrong but existing* index does not error, it silently pins a bad plan, so
/// a second direction whose columns are spelled differently must not be able
/// to produce a valid-but-wrong index name here.
fn extends_closure_sql(direction: ExtendsDirection) -> String {
    let DirectionColumns {
        step_from,
        step_to,
        index,
    } = direction.columns();
    format!(
        r#"WITH RECURSIVE closure(type_id, depth) AS (
                SELECT ?1, 0
                UNION
                SELECT r.{step_to}, c.depth + 1
                FROM closure c
                JOIN relationship r INDEXED BY {index}
                  ON r.{step_from} = c.type_id AND r.relationship_type = ?2
                WHERE c.depth < {max_depth}
            )
            SELECT DISTINCT type_id FROM closure"#,
        step_to = step_to,
        step_from = step_from,
        index = index,
        max_depth = crate::schema::extends_chain::MAX_EXTENDS_DEPTH,
    )
}

/// Which way an `extends` closure walk runs.
///
/// Getting the endpoint swap wrong inverts the closure silently, so the case
/// is named rather than passed as bare column strings. Only `Descendants` has
/// a caller — see [`SqliteStore::walk_extends_closure`] for why ancestry is
/// resolved in-memory instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtendsDirection {
    /// Base type → every schema transitively extending it.
    Descendants,
}

/// The three SQL identifiers one [`ExtendsDirection`] decides.
struct DirectionColumns {
    /// The column matched against the frontier.
    step_from: &'static str,
    /// The column yielding the next node.
    step_to: &'static str,
    /// The composite index whose leading column is `step_from`, pinned with
    /// `INDEXED BY` so the recursive step cannot drive off `idx_rel_type`.
    index: &'static str,
}

impl ExtendsDirection {
    /// Descendants match on `out_node` (the parent) and yield `in_node` (the
    /// child); an ancestor walk would do the reverse and pin `idx_rel_in`.
    fn columns(self) -> DirectionColumns {
        match self {
            ExtendsDirection::Descendants => DirectionColumns {
                step_from: "out_node",
                step_to: "in_node",
                // `idx_rel_out (out_node, relationship_type)` — the composite
                // whose leading column is the endpoint being matched.
                index: "idx_rel_out",
            },
        }
    }
}

/// SQL fragment excluding the built-in structural relationship types, for
/// queries that must see only schema-declared relationships. One definition so
/// every declaration query scopes identically.
fn builtin_exclusion_sql(column: &str) -> String {
    let quoted: Vec<String> = BUILTIN_RELATIONSHIP_NAMES
        .iter()
        .map(|n| format!("'{}'", n))
        .collect();
    format!("{} NOT IN ({})", column, quoted.join(", "))
}

/// The node a declaration's edge points at: the target type's schema node, or
/// the declaring schema itself when there is none to point at.
///
/// A declaration with no target type has no target schema. Neither has one
/// that targets schema nodes (a skill's `applies_to`): schemas are described
/// by the type registry, not by a schema node of their own. The declared
/// target still travels in the edge's properties, which is where a
/// declaration is read back from.
pub(crate) fn declaration_out_node<'a>(schema_id: &'a str, rel: &'a SchemaRelationship) -> &'a str {
    match rel.target_type.as_deref() {
        Some(target) if !crate::models::CoreNodeType::Schema.is_exactly(target) => target,
        _ => schema_id,
    }
}

/// SQL expression yielding a built-in relationship's reverse name from its
/// forward name, for use as an INSERT's `reverse_relationship_type` value.
///
/// `type_expr` is interpolated into SQL unescaped, so it must be a bound
/// placeholder (`?4`) or a column name — never user input. The mapping itself
/// comes from compile-time constants and carries no injection risk.
///
/// Derived from [`BUILTIN_RELATIONSHIPS`] rather than written out per call
/// site: every path that creates a built-in edge — and there are many, spread
/// across three modules — must populate the column identically, and a hand-typed
/// literal at each one is a mapping duplicated a dozen times with a dozen
/// chances to diverge. `NULL` for anything not built-in, which is correct: a
/// schema-declared edge's reverse name comes from its own declaration, written
/// explicitly by `set_schema_declarations`.
fn builtin_reverse_name_sql(type_expr: &str) -> String {
    let arms: Vec<String> = BUILTIN_RELATIONSHIPS
        .iter()
        .map(|(forward, reverse)| format!("WHEN '{forward}' THEN '{reverse}'"))
        .collect();
    format!("(CASE {type_expr} {} END)", arms.join(" "))
}

/// The outcome of replacing a schema's relationship declarations, itemized so
/// the service layer can emit one domain event per actual change (created /
/// updated / deleted edge). Unchanged declarations keep their row and id and
/// appear in none of the lists.
#[derive(Debug, Default)]
pub struct SchemaDeclarationChanges {
    /// (relationship row id, out_node, declaration) for newly inserted edges.
    pub created: Vec<(String, String, SchemaRelationship)>,
    /// (relationship row id, out_node, declaration) for edges whose stored
    /// declaration (properties and/or target endpoint) was rewritten in place.
    pub updated: Vec<(String, String, SchemaRelationship)>,
    /// (relationship row id, out_node, relationship name) for removed edges.
    pub deleted: Vec<(String, String, String)>,
}

/// Resolves incoming `mentions` sources to their containers: a single query,
/// seeding one row per mentioning source and walking `has_child` upward from
/// each seed in lockstep (one recursive step per depth level, not per source)
/// until each branch runs out of parents. `top` keeps only the deepest row per
/// source (its root), unless the source is itself a task, a chat or a chat
/// message (or of a type extending one), which is its own container: a
/// message is reported as itself so a reader can open its chat at that
/// message. Takes one bound parameter (`?1`, the target node id).
///
/// IMPORTANT: the recursive step is written as a correlated subquery
/// (`(SELECT r.in_node FROM relationship r WHERE r.out_node = w.nid AND
/// r.relationship_type = 'has_child')`) rather than a `JOIN ... WHERE
/// r.relationship_type = 'has_child'`. The join form lets SQLite pick
/// `idx_rel_type` (relationship_type) as the driving index and scan every
/// `has_child` edge in the database per recursive step; the correlated
/// subquery form forces the `out_node = ?` lookup to use `idx_rel_out
/// (out_node, relationship_type)` instead, which is the difference between an
/// 8ms query and a 393ms query on a database with ~31k `has_child` edges. Do
/// not "simplify" this back into a join — the query-plan regression test in
/// this file's `#[cfg(test)] mod tests` runs this exact query and fails if
/// the plan ever falls back to `idx_rel_type`.
fn mention_containers_query() -> String {
    format!(
        r#"WITH RECURSIVE
    src(sid) AS (
        SELECT DISTINCT in_node FROM relationship
        WHERE out_node = ?1 AND relationship_type = 'mentions'
    ),
    walk(sid, nid, d) AS (
        SELECT sid, sid, 0 FROM src
        UNION ALL
        SELECT w.sid,
               (SELECT r.in_node FROM relationship r
                WHERE r.out_node = w.nid AND r.relationship_type = 'has_child'),
               w.d + 1
        FROM walk w
        WHERE w.d < 100
          AND EXISTS (SELECT 1 FROM relationship r
                      WHERE r.out_node = w.nid AND r.relationship_type = 'has_child')
    ),
    top AS (
        SELECT sid, nid, ROW_NUMBER() OVER (PARTITION BY sid ORDER BY d DESC) AS rn
        FROM walk
    )
SELECT DISTINCT
    CASE WHEN {own_container}
         THEN t.sid ELSE t.nid END AS container_id
FROM top t WHERE t.rn = 1"#,
        own_container = crate::db::schema::is_a_sql(
            "(SELECT node_type FROM node WHERE id = t.sid)",
            &[
                crate::models::CoreNodeType::Task,
                crate::models::CoreNodeType::AiChat,
                crate::models::CoreNodeType::AiChatMessage,
            ],
        )
    )
}

/// `IN (...)` chunk size for the root-only membership check — well under
/// SQLite's compiled SQLITE_MAX_VARIABLE_NUMBER (32766).
const ROOT_ONLY_ID_CHUNK: usize = 900;

/// The deduplicated member ids of a root-only membership check, chunked for
/// [`root_only_membership_query`]. Shared by
/// `SqliteStore::assert_root_only_membership` and its `_in_tx` twin so the two
/// differ only in which connection they read through.
fn root_only_membership_chunks<'a>(member_ids: &[&'a str]) -> Vec<Vec<&'a str>> {
    let mut unique: Vec<&str> = member_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    unique
        .chunks(ROOT_ONLY_ID_CHUNK)
        .map(<[&str]>::to_vec)
        .collect()
}

/// `(id, node_type, has_parent, is_person)` for each id in `chunk`, with its
/// bound params. `is_person` is resolved through the type's `extends` chain,
/// so a subtype of `person` is a person.
fn root_only_membership_query(chunk: &[&str]) -> (String, Vec<libsql::Value>) {
    let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
    let sql = format!(
        "SELECT n.id, n.node_type, \
         EXISTS(SELECT 1 FROM relationship r \
                WHERE r.out_node = n.id AND r.relationship_type = 'has_child'), \
         {} \
         FROM node n WHERE n.id IN ({})",
        crate::db::schema::is_a_sql("n.node_type", &[crate::models::CoreNodeType::Person]),
        placeholders.join(", ")
    );
    let params = chunk
        .iter()
        .map(|id| libsql::Value::Text(id.to_string()))
        .collect();
    (sql, params)
}

/// The root-only membership rule (ADR-059 §2) for one row of
/// [`root_only_membership_query`], shared by both guard twins: a collection
/// member may also have a `has_child` parent only when it is a person. There
/// is no collection exemption — a collection is always a root (its
/// `must_be_root` structural rule), so it can never reach this with a parent.
fn check_root_only_member(
    id: String,
    node_type: String,
    has_parent: i64,
    is_person: i64,
) -> Result<()> {
    if has_parent != 0 && is_person == 0 {
        let detail = format!(
            "content node '{}' (type '{}') has a parent, so it cannot be a member of a collection directly — file its root node instead",
            id, node_type
        );
        return Err(anyhow::Error::new(
            super::TreeInvariantViolation::member_of_not_root(id, Vec::new(), detail),
        ));
    }
    Ok(())
}

/// What [`SqliteStore::bulk_create_has_child`] did with a batch.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct BulkHasChildOutcome {
    /// `(parent, child, order)` for each edge inserted.
    pub created: Vec<(String, String, f64)>,
    /// `(parent, child)` for each edge skipped because it would close a loop.
    pub skipped_cycles: Vec<(String, String)>,
}

impl SqliteStore {
    pub async fn create_mention(&self, source_id: &str, target_id: &str) -> Result<Option<String>> {
        // Guard spans the existence check and the insert: without it two
        // concurrent calls both see "no mention" and both insert.
        let db = self.write().await;
        let mut rows = db.query(
            "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'mentions'",
            libsql::params![source_id.to_string(), target_id.to_string()],
        ).await.context("Failed to check for existing mention")?;

        if rows.next().await?.is_some() {
            return Ok(None);
        }

        let rel_id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        db.execute(
            "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'mentions', 'mentioned_by', '{}', 1, ?4, ?5)",
            libsql::params![rel_id.clone(), source_id.to_string(), target_id.to_string(), now.clone(), now],
        ).await.context("Failed to create mention")?;

        Ok(Some(rel_id))
    }

    pub async fn delete_mention(&self, source_id: &str, target_id: &str) -> Result<Option<String>> {
        // Guard spans the id lookup and the delete, so the id reported as
        // deleted is the row this call actually removed.
        let db = self.write().await;
        let mut rows = db.query(
            "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'mentions'",
            libsql::params![source_id.to_string(), target_id.to_string()],
        ).await.context("Failed to get mention id")?;

        let existing_id: Option<String> = if let Some(row) = rows.next().await? {
            Some(row.get(0)?)
        } else {
            None
        };

        db.execute(
            "DELETE FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'mentions'",
            libsql::params![source_id.to_string(), target_id.to_string()],
        ).await.context("Failed to delete mention")?;

        Ok(existing_id.map(|id| format!("relationship:{}", id)))
    }

    pub async fn get_outgoing_mentions(&self, node_id: &str) -> Result<Vec<String>> {
        let mut rows = match self.read().await?.query(
            "SELECT out_node FROM relationship WHERE in_node = ?1 AND relationship_type = 'mentions'",
            libsql::params![node_id.to_string()],
        ).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("Failed to query outgoing mentions for {}: {}", node_id, e);
                return Ok(Vec::new());
            }
        };

        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get(0)?);
        }
        Ok(ids)
    }

    /// The ids of the nodes that mention `node_id`. Backlinks are a list: an
    /// archived node is not in it (ADR-087 §2). A chat message is.
    pub async fn get_incoming_mentions(&self, node_id: &str) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT r.in_node FROM relationship r JOIN node n ON n.id = r.in_node WHERE r.out_node = ?1 AND r.relationship_type = 'mentions'{}",
            Self::and_participates("n")
        );
        let mut rows = self
            .read()
            .await?
            .query(&sql, libsql::params![node_id.to_string()])
            .await
            .context("Failed to get incoming mentions")?;

        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get(0)?);
        }
        Ok(ids)
    }

    pub async fn get_incoming_mention_containers(
        &self,
        node_id: &str,
    ) -> Result<Vec<crate::models::NodeReference>> {
        let start = std::time::Instant::now();

        // Scoped so the cursor (and the reader connection it owns — see
        // `ReadConn::query`'s doc comment) drops before the batch container
        // fetch below checks out a second reader connection.
        let mut container_ids: HashSet<String> = HashSet::new();
        {
            let mut rows = self
                .read()
                .await?
                .query(
                    &mention_containers_query(),
                    libsql::params![node_id.to_string()],
                )
                .await
                .context("Failed to resolve mentioning containers")?;

            while let Some(row) = rows.next().await? {
                container_ids.insert(row.get(0)?);
            }
        }

        if container_ids.is_empty() {
            return Ok(Vec::new());
        }

        // Batch fetch containers. Chunk under SQLite's compiled
        // SQLITE_MAX_VARIABLE_NUMBER (32766) — a node mentioned from a very large
        // number of sources would otherwise blow the ceiling in one `IN (...)`.
        const ID_CHUNK: usize = 900;
        let container_id_list: Vec<String> = container_ids.into_iter().collect();
        let mut result = Vec::new();
        for chunk in container_id_list.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            // Backlinks are a list: an archived container is not in it
            // (ADR-087 §2). A chat message is.
            let sql = format!(
                "SELECT id, title, node_type FROM node WHERE id IN ({}){}",
                placeholders.join(", "),
                Self::and_participates("")
            );
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            let mut container_rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to fetch containers")?;

            while let Some(row) = container_rows.next().await? {
                result.push(crate::models::NodeReference {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    node_type: row.get(2)?,
                });
            }
        }

        tracing::debug!(
            "get_incoming_mention_containers: {} containers in {:?} for node_id={}",
            result.len(),
            start.elapsed(),
            node_id
        );

        Ok(result)
    }

    async fn get_next_order_for_relationship(
        &self,
        node_id: &str,
        relationship_type: &str,
        use_out_as_anchor: bool,
    ) -> Result<f64> {
        let anchor_field = if use_out_as_anchor {
            "out_node"
        } else {
            "in_node"
        };
        let sql = format!(
            "SELECT json_extract(properties, '$.order') as ord FROM relationship WHERE {} = ?1 AND relationship_type = ?2 ORDER BY json_extract(properties, '$.order') DESC LIMIT 1",
            anchor_field
        );

        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![node_id.to_string(), relationship_type.to_string()],
            )
            .await
            .context("Failed to get last order for relationship")?;

        // presence-not-sign — append after the max sibling even when its
        // order is <= 0 (a `> 0.0` sentinel misreads a lone child at 0.0 as none).
        let last_order: Option<f64> = if let Some(row) = rows.next().await? {
            Some(edge_order(&row, 0)?.unwrap_or(0.0))
        } else {
            None
        };

        Ok(FractionalOrderCalculator::calculate_order(last_order, None))
    }

    /// `_in_tx` twin of [`Self::get_next_member_order`]: the order key that
    /// appends after the collection's current last member, read through the
    /// caller's transaction so the key and the edge written with it commit
    /// together.
    pub(crate) async fn get_next_member_order_in_tx(
        tx: &Tx<'_>,
        collection_id: &str,
    ) -> Result<f64> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT json_extract(properties, '$.order') as ord FROM relationship WHERE out_node = ?1 AND relationship_type = 'member_of' ORDER BY json_extract(properties, '$.order') DESC LIMIT 1",
                libsql::params![collection_id.to_string()],
            )
            .await
            .context("Failed to get last member order")?;
        let last_order: Option<f64> = if let Some(row) = rows.next().await? {
            Some(edge_order(&row, 0)?.unwrap_or(0.0))
        } else {
            None
        };
        Ok(FractionalOrderCalculator::calculate_order(last_order, None))
    }

    pub async fn get_next_member_order(&self, collection_id: &str) -> Result<f64> {
        self.get_next_order_for_relationship(collection_id, "member_of", true)
            .await
    }

    /// Append a `has_child` edge from `parent_id` to `child_id`, assigning the
    /// next fractional sibling order — reading the current max order, computing
    /// the next key, and inserting the edge as ONE atomic unit under the store's
    /// write guard. The ordered `has_child` analogue of `add_to_collection`'s
    /// `member_of` path.
    ///
    /// Splitting the read from the write (a separate "get next order" call
    /// followed by a generic relationship insert) let a concurrent reorder
    /// interleave between them, so two appends computed the same order key
    /// against a now-stale max and collided. Holding the guard across the
    /// read → compute → write serializes this against `move_node`,
    /// `create_child_node_atomic`, and `move_children_to_parent`, matching their
    /// discipline. The guard scopes exactly the order read/compute/write — no
    /// unrelated async work runs under it.
    ///
    /// No re-entrancy: `get_next_order_for_relationship` reads through the
    /// read-only connection and the raw INSERT uses this guard, so nothing
    /// re-acquires it.
    ///
    /// Uses `INSERT OR IGNORE` (matching `create_generic_relationship`) so a
    /// duplicate edge — already guarded by the caller's existence check — is a
    /// benign no-op rather than a unique-index error. Returns the assigned order
    /// and the new relationship id.
    ///
    /// `child_id` is an existing node, so the edge is refused with a
    /// `TreeInvariantViolation` when it would close a cycle or give a parent
    /// to a node that must stay a root (see `assert_may_gain_parent`). Both
    /// guards read through reader connections, so they run under the write
    /// guard — no other writer can invalidate them before the INSERT.
    pub async fn append_child_edge(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(f64, String)> {
        let db = self.write().await;

        self.validate_no_cycle(parent_id, child_id).await?;
        self.assert_may_gain_parent(&[(parent_id, child_id)])
            .await?;

        let new_order = self
            .get_next_order_for_relationship(parent_id, "has_child", false)
            .await?;

        let rel_id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let props = serde_json::json!({ "order": new_order }).to_string();
        db.execute(
            "INSERT OR IGNORE INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
            libsql::params![rel_id.clone(), parent_id.to_string(), child_id.to_string(), props, now.clone(), now],
        ).await.context("Failed to insert has_child edge")?;

        Ok((new_order, rel_id))
    }

    /// ADR-059 §2 — a content node may hold a `member_of` edge only when it is a
    /// **root** node (no `has_child` parent). Person nodes are exempt: a person's
    /// membership says who belongs to a collection, not where content is filed. A
    /// collection needs no exemption: it is always a root (its `must_be_root`
    /// structural rule). Enforced at the store's three `member_of` INSERT sites
    /// (`add_to_collection`, `bulk_add_to_collections`, and the generic
    /// `create_generic_relationship` when its `rel_type` is `member_of`), so every
    /// write path is covered without a per-path check: CLI, graph import, play
    /// `add_relationship`, and any batched caller of `bulk_add_to_collections`. A
    /// batched, chunked query keeps the bulk path a single round trip.
    /// Members that don't exist yet are left to the INSERT's foreign-key check.
    async fn assert_root_only_membership(&self, member_ids: &[&str]) -> Result<()> {
        if member_ids.is_empty() {
            return Ok(());
        }
        for chunk in root_only_membership_chunks(member_ids) {
            let (sql, params) = root_only_membership_query(&chunk);
            let mut rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to validate root-only membership")?;
            while let Some(row) = rows.next().await? {
                check_root_only_member(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)?;
            }
        }
        Ok(())
    }

    /// `_in_tx` twin of [`Self::assert_root_only_membership`] (ADR-069 §1a),
    /// needed by invariant-rule `add_relationship` actions (ADR-060 §1): the
    /// member being checked is very often the node this same transaction just
    /// inserted, which the pooled reader connection `assert_root_only_membership`
    /// uses cannot see until commit. Reads via `tx.conn()` instead, so a
    /// membership edge added in the same transaction that created the member
    /// (or gave it a parent) is checked against this transaction's own view.
    async fn assert_root_only_membership_in_tx(tx: &Tx<'_>, member_ids: &[&str]) -> Result<()> {
        if member_ids.is_empty() {
            return Ok(());
        }
        for chunk in root_only_membership_chunks(member_ids) {
            let (sql, params) = root_only_membership_query(&chunk);
            let mut rows = tx
                .conn()
                .query(&sql, params)
                .await
                .context("Failed to validate root-only membership")?;
            while let Some(row) = rows.next().await? {
                check_root_only_member(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)?;
            }
        }
        Ok(())
    }

    /// `_in_tx` twin of [`Self::check_relationship_exists`] (ADR-069 §1a).
    pub(crate) async fn check_relationship_exists_in_tx(
        tx: &Tx<'_>,
        source_id: &str,
        rel_type: &str,
    ) -> Result<i64> {
        let mut rows = tx.conn().query(
            "SELECT COUNT(*) as cnt FROM relationship WHERE in_node = ?1 AND relationship_type = ?2",
            libsql::params![source_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to check relationship existence")?;
        let row = rows
            .next()
            .await
            .context("No row returned")?
            .ok_or_else(|| anyhow::anyhow!("Empty result for relationship count"))?;
        Ok(row.get::<i64>(0).unwrap_or(0))
    }

    /// Counterpart to [`Self::check_relationship_exists_in_tx`] for the
    /// TARGET end of a relationship type, regardless of which source(s) the
    /// edges come from. Returns `(relationship id, source id, source node
    /// type)` for every edge into `target_id` (`out_node = target_id`) of
    /// the same `relationship_type`, so a `reverse_cardinality: One` target
    /// end can be enforced — and, when violated, the offending edge(s)
    /// evicted — the same way `check_relationship_exists_in_tx` enforces the
    /// forward side.
    ///
    /// The source's type, not just a count or id list: the store keys an
    /// edge on `relationship_type` alone, so two schemas that both declare
    /// the same forward name toward the same target type (e.g.
    /// `person.tasks` and `project.tasks`, both targeting `task`, with
    /// distinct reverse names `assignee`/`project`) share the same stored
    /// `relationship_type`. A raw count would treat them as one relationship
    /// and evict/reject a legitimate edge from the second schema because
    /// the first schema already has one. The caller resolves each returned
    /// type against the ADR-078 `extends` chain to keep only the edges that
    /// belong to the same declaration being validated.
    pub(crate) async fn get_relationship_edges_into_target_in_tx(
        tx: &Tx<'_>,
        target_id: &str,
        rel_type: &str,
    ) -> Result<Vec<(String, String, String)>> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT r.id, n.id, n.node_type FROM node n JOIN relationship r ON r.in_node = n.id \
                 WHERE r.out_node = ?1 AND r.relationship_type = ?2",
                libsql::params![target_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to get reverse relationship edges")?;
        let mut edges = Vec::new();
        while let Some(row) = rows.next().await? {
            edges.push((
                row.get::<String>(0)?,
                row.get::<String>(1)?,
                row.get::<String>(2)?,
            ));
        }
        Ok(edges)
    }

    /// Counterpart to [`Self::get_relationship_edges_into_target_in_tx`] for
    /// the SOURCE end: every edge already going out of `source_id` of
    /// `rel_type`, as `(relationship id, target id)`. Used to evict a
    /// source's prior edge(s) when replacing a `cardinality: One`
    /// relationship's target — unlike the reverse case, no cross-schema
    /// ambiguity is possible here, since a single node has exactly one type.
    pub(crate) async fn get_relationship_edges_from_source_in_tx(
        tx: &Tx<'_>,
        source_id: &str,
        rel_type: &str,
    ) -> Result<Vec<(String, String)>> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT id, out_node FROM relationship WHERE in_node = ?1 AND relationship_type = ?2",
                libsql::params![source_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to get forward relationship edges")?;
        let mut edges = Vec::new();
        while let Some(row) = rows.next().await? {
            edges.push((row.get::<String>(0)?, row.get::<String>(1)?));
        }
        Ok(edges)
    }

    /// `_in_tx` twin of [`Self::get_parent_id`] (ADR-069 §1a).
    ///
    /// Reads the CHILD side (`out_node`), unlike
    /// [`Self::check_relationship_exists_in_tx`], which counts a node's
    /// outgoing edges by `in_node`. "Does this node already have a parent?" is
    /// the opposite direction from "does this node have children?".
    pub(crate) async fn get_parent_id_in_tx(tx: &Tx<'_>, child_id: &str) -> Result<Option<String>> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT in_node FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child' LIMIT 1",
                libsql::params![child_id.to_string()],
            )
            .await
            .context("Failed to get parent id")?;
        if let Some(row) = rows.next().await? {
            Ok(Some(row.get::<String>(0)?))
        } else {
            Ok(None)
        }
    }

    /// The last child of `parent_id` in sibling order, not counting
    /// `excluding`, read inside `tx` so the answer is the order the caller's
    /// write will extend. `None` when the parent has no other child. Children
    /// with equal order keys are ordered by edge id, as `respread_children`
    /// orders them, so the child returned is the one a re-spread puts last.
    pub(crate) async fn last_child_id_in_tx(
        tx: &Tx<'_>,
        parent_id: &str,
        excluding: &str,
    ) -> Result<Option<String>> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT out_node FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child' AND out_node != ?2 ORDER BY json_extract(properties, '$.order') DESC, id DESC LIMIT 1",
                libsql::params![parent_id.to_string(), excluding.to_string()],
            )
            .await
            .context("Failed to get last child id")?;
        match rows.next().await? {
            Some(row) => Ok(Some(row.get::<String>(0)?)),
            None => Ok(None),
        }
    }

    /// `_in_tx` twin of [`Self::get_relationship_id`] (ADR-069 §1a).
    pub(crate) async fn get_relationship_id_in_tx(
        tx: &Tx<'_>,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
    ) -> Result<Option<String>> {
        let mut rows = tx.conn().query(
            "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3 LIMIT 1",
            libsql::params![source_id.to_string(), target_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to get relationship ID")?;
        if let Some(row) = rows.next().await? {
            Ok(Some(row.get::<String>(0)?))
        } else {
            Ok(None)
        }
    }

    /// `_in_tx` twin of [`Self::relationship_exists`] (ADR-069 §1a).
    pub(crate) async fn relationship_exists_in_tx(
        tx: &Tx<'_>,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
    ) -> Result<bool> {
        let mut rows = tx.conn().query(
            "SELECT 1 FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3 LIMIT 1",
            libsql::params![source_id.to_string(), target_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to check existing relationship")?;
        Ok(rows.next().await?.is_some())
    }

    /// `_in_tx` twin of [`Self::create_generic_relationship`] (ADR-069 §1a).
    /// Covers the same ADR-059 §2 `member_of` root-only gate and `has_child`
    /// tree guards, read through `tx.conn()`. Does not
    /// implement the atomic-auto-order paths `add_to_collection`/
    /// `append_child_edge` provide for `member_of`/`has_child` with no
    /// explicit `order` — a caller needing those must supply an explicit
    /// `order` in `properties` (enforced at save time for invariant rules by
    /// `playbook::validation`, since the atomic read-current-max-then-write
    /// those two helpers do has no transaction-scoped twin here).
    pub(crate) async fn create_generic_relationship_in_tx(
        tx: &Tx<'_>,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
        reverse_name: Option<&str>,
        properties: &serde_json::Value,
    ) -> Result<String> {
        super::refuse_author_link(rel_type)?;
        match rel_type {
            "member_of" => Self::assert_root_only_membership_in_tx(tx, &[source_id]).await?,
            "has_child" => {
                Self::validate_no_cycle_in_tx(tx, source_id, target_id).await?;
                Self::assert_may_gain_parent_in_tx(tx, &[(source_id, target_id)]).await?;
            }
            _ => {}
        }
        let now = chrono::Utc::now().to_rfc3339();
        let rel_id = uuid::Uuid::new_v4().to_string();
        let props_json = serde_json::to_string(properties).unwrap_or_else(|_| "{}".to_string());
        // `rel_type` is dynamic here. A DECLARED relationship's reverse name
        // comes from its own declaration and is passed in by the caller, which
        // has it in hand from schema validation; a BUILT-IN's is derived in SQL
        // from the forward name that lands in the row. `COALESCE` takes
        // whichever applies, so neither kind can end up NULL.
        let sql = format!(
            "INSERT OR IGNORE INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
             VALUES (?1, ?2, ?3, ?4, COALESCE(?8, {}), ?5, 1, ?6, ?7)",
            builtin_reverse_name_sql("?4")
        );
        tx.conn()
            .execute(
                &sql,
                libsql::params![
                    rel_id.clone(),
                    source_id.to_string(),
                    target_id.to_string(),
                    rel_type.to_string(),
                    props_json,
                    now.clone(),
                    now,
                    reverse_name.map(str::to_string)
                ],
            )
            .await
            .context("Failed to create generic relationship")?;
        Ok(rel_id)
    }

    /// `_in_tx` twin of [`Self::delete_generic_relationship`] (ADR-069 §1a).
    pub(crate) async fn delete_generic_relationship_in_tx(
        tx: &Tx<'_>,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
    ) -> Result<()> {
        super::refuse_author_link(rel_type)?;
        // Removing a parent edge leaves the child a root, which its type may
        // not allow (ADR-089). No trigger sees a missing edge.
        if rel_type == "has_child" {
            Self::assert_node_may_be_root_in_tx(tx, target_id).await?;
        }
        tx.conn()
            .execute(
                "DELETE FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3",
                libsql::params![
                    source_id.to_string(),
                    target_id.to_string(),
                    rel_type.to_string()
                ],
            )
            .await
            .context("Failed to delete relationship")?;
        Ok(())
    }

    pub async fn add_to_collection(
        &self,
        member_id: &str,
        collection_id: &str,
        edge_data: &serde_json::Value,
    ) -> Result<Option<(String, serde_json::Value)>> {
        self.assert_root_only_membership(&[member_id]).await?;

        // A collection filed into another collection can close a hierarchy cycle
        // (A member_of B + B member_of A), corrupting the member walk into a loop.
        // The per-row service path guards this; guard the raw store path too so
        // direct callers (e.g. markdown import) are covered without relying on the
        // service. Content/person members have no member_of descendants and can't
        // cycle, so the check is limited to collection-typed members.
        let member_is_collection = match self.get_node_type(member_id).await? {
            Some(node_type) => {
                self.type_is_a(&node_type, crate::models::CoreNodeType::Collection)
                    .await?
            }
            None => false,
        };
        if member_is_collection {
            self.validate_no_member_of_cycle(member_id, collection_id)
                .await?;
        }

        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin add_to_collection transaction")?;

        let mut rows = tx
            .query(
                "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'member_of' LIMIT 1",
                libsql::params![member_id.to_string(), collection_id.to_string()],
            )
            .await
            .context("Failed to check existing membership")?;

        if rows.next().await?.is_some() {
            return Ok(None);
        }

        let mut order_rows = tx
            .query(
                "SELECT json_extract(properties, '$.order') as ord FROM relationship WHERE out_node = ?1 AND relationship_type = 'member_of' ORDER BY json_extract(properties, '$.order') DESC LIMIT 1",
                libsql::params![collection_id.to_string()],
            )
            .await
            .context("Failed to get last member order")?;

        // presence-not-sign — append after the max member even at order <= 0.
        let last_order: Option<f64> = if let Some(row) = order_rows.next().await? {
            Some(edge_order(&row, 0)?.unwrap_or(0.0))
        } else {
            None
        };
        let new_order = FractionalOrderCalculator::calculate_order(last_order, None);

        let mut props_obj = match edge_data {
            serde_json::Value::Object(map) => map.clone(),
            serde_json::Value::Null => serde_json::Map::new(),
            other => {
                // Every current caller passes an object or `json!({})`; a
                // non-object, non-null edge_data is a caller bug. Coerce to an
                // empty map rather than failing the membership write, but log
                // it — silent data loss here would otherwise be invisible.
                tracing::debug!(
                    "add_to_collection: edge_data for member_of({member_id} -> {collection_id}) \
                     was neither an object nor null ({other}); ignoring it"
                );
                serde_json::Map::new()
            }
        };
        props_obj.insert("order".to_string(), serde_json::json!(new_order));
        let merged_props = serde_json::Value::Object(props_obj);

        let rel_id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let props = merged_props.to_string();

        tx.execute(
            "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'member_of', 'has_member', ?4, 1, ?5, ?6)",
            libsql::params![rel_id.clone(), member_id.to_string(), collection_id.to_string(), props, now.clone(), now],
        )
        .await
        .context("Failed to add to collection")?;

        tx.commit()
            .await
            .context("Failed to commit add_to_collection")?;

        Ok(Some((rel_id, merged_props)))
    }

    pub async fn remove_from_collection(
        &self,
        member_id: &str,
        collection_id: &str,
    ) -> Result<Option<String>> {
        // Guard spans the id lookup and the delete, so the id reported as
        // removed is the row this call actually removed.
        let db = self.write().await;
        let mut rows = db.query(
            "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'member_of'",
            libsql::params![member_id.to_string(), collection_id.to_string()],
        ).await.context("Failed to get membership ID")?;

        let existing_id: Option<String> = if let Some(row) = rows.next().await? {
            Some(row.get(0)?)
        } else {
            None
        };

        db.execute(
            "DELETE FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'member_of'",
            libsql::params![member_id.to_string(), collection_id.to_string()],
        ).await.context("Failed to remove from collection")?;

        Ok(existing_id.map(|id| format!("relationship:{}", id)))
    }

    pub async fn get_node_memberships(&self, node_id: &str) -> Result<Vec<String>> {
        let mut rows = self.read().await?.query(
            "SELECT out_node FROM relationship WHERE in_node = ?1 AND relationship_type = 'member_of'",
            libsql::params![node_id.to_string()],
        ).await.context("Failed to get node memberships")?;

        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get(0)?);
        }
        Ok(ids)
    }

    /// `_in_tx` twin of [`Self::get_node_memberships`] (ADR-069 §1a).
    pub(crate) async fn get_node_memberships_in_tx(
        tx: &Tx<'_>,
        node_id: &str,
    ) -> Result<Vec<String>> {
        let mut rows = tx.conn().query(
            "SELECT out_node FROM relationship WHERE in_node = ?1 AND relationship_type = 'member_of'",
            libsql::params![node_id.to_string()],
        ).await.context("Failed to get node memberships")?;

        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get(0)?);
        }
        Ok(ids)
    }

    /// Every `member_of` edge, as `(member_id, collection_id)`, whose member node
    /// has at least `min_memberships` `member_of` edges and whose `node_type` is
    /// not in `exclude_member_types`. A `min_memberships` below 1 behaves as 1;
    /// an unknown type excludes nothing. The order is unspecified.
    pub async fn member_of_edges(
        &self,
        min_memberships: usize,
        exclude_member_types: &[&str],
    ) -> Result<Vec<(String, String)>> {
        // Every member has at least one edge, so a threshold of 0 already
        // matches what 1 does. The clamp only states the documented contract.
        let mut params: Vec<libsql::Value> = vec![libsql::Value::Integer(
            i64::try_from(min_memberships.max(1)).unwrap_or(i64::MAX),
        )];

        // `?1` is the threshold; the excluded types bind to `?2..`.
        let mut exclusion = String::new();
        if !exclude_member_types.is_empty() {
            let placeholders: Vec<String> = (2..=exclude_member_types.len() + 1)
                .map(|i| format!("?{i}"))
                .collect();
            exclusion = format!("AND n.node_type NOT IN ({}) ", placeholders.join(", "));
            params.extend(
                exclude_member_types
                    .iter()
                    .map(|node_type| libsql::Value::Text((*node_type).to_string())),
            );
        }

        let sql = format!(
            "SELECT r.in_node, r.out_node FROM relationship r \
             JOIN node n ON n.id = r.in_node \
             WHERE r.relationship_type = 'member_of' \
               {exclusion}\
               AND r.in_node IN ( \
                 SELECT in_node FROM relationship \
                 WHERE relationship_type = 'member_of' \
                 GROUP BY in_node HAVING COUNT(*) >= ?1 \
               )"
        );

        let mut rows = self
            .read()
            .await?
            .query(&sql, params)
            .await
            .context("Failed to read member_of edges")?;

        let mut edges = Vec::new();
        while let Some(row) = rows.next().await? {
            let member: String = row.get(0)?;
            let collection: String = row.get(1)?;
            edges.push((member, collection));
        }
        Ok(edges)
    }

    /// A collection's direct members, in member order. An archived member
    /// is left out unless `include_archived` (ADR-087 §2).
    pub async fn get_collection_members(
        &self,
        collection_id: &str,
        include_archived: bool,
    ) -> Result<Vec<Node>> {
        let start = std::time::Instant::now();

        let sql = format!(
            "SELECT n.* FROM node n JOIN relationship r ON r.in_node = n.id WHERE r.out_node = ?1 AND r.relationship_type = 'member_of'{} ORDER BY json_extract(r.properties, '$.order') ASC",
            Self::and_default_query_conditions("n", include_archived)
        );
        let mut rows = self
            .read()
            .await?
            .query(&sql, libsql::params![collection_id.to_string()])
            .await
            .context("Failed to get collection members")?;

        let mut nodes = Vec::new();
        while let Some(row) = rows.next().await? {
            nodes.push(Self::row_to_node(&row)?);
        }

        tracing::debug!(
            "get_collection_members: {:?} for {} nodes",
            start.elapsed(),
            nodes.len()
        );

        Ok(nodes)
    }

    /// Restricted to participating collections, matching the pattern
    /// `find_conflicting_unique` established for the schema-declared `unique`
    /// mechanism (ADR-065): an archived collection no longer holds its name,
    /// so archiving one and creating a new collection with the same name is a
    /// legitimate way to free up that name rather than a collision. An
    /// archived collection is reached by id.
    pub async fn get_collection_by_name(&self, name: &str) -> Result<Option<Node>> {
        let normalized = name.to_ascii_lowercase();

        // Drain and drop the cursor before `get_node` checks out a second reader
        // connection — see `ReadRows` in `connections.rs`.
        let id: Option<String> = {
            let mut rows = self
                .read()
                .await?
                .query(
                    &format!(
                        "SELECT id FROM node WHERE {} AND LOWER(title) = ?1 \
                         AND {} LIMIT 1",
                        crate::db::schema::is_a_sql(
                            "node_type",
                            &[crate::models::CoreNodeType::Collection]
                        ),
                        crate::governance::participates_sql("")
                    ),
                    libsql::params![normalized],
                )
                .await
                .context("Failed to search for collection by name")?;
            match rows.next().await? {
                Some(row) => Some(row.get(0)?),
                None => None,
            }
        };

        match id {
            Some(id) => self.get_node(&id).await,
            None => Ok(None),
        }
    }

    pub async fn get_collections_by_names(
        &self,
        names: &[String],
    ) -> Result<HashMap<String, Node>> {
        if names.is_empty() {
            return Ok(HashMap::new());
        }

        let normalized: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
        let placeholders: Vec<String> = (1..=normalized.len()).map(|i| format!("?{}", i)).collect();
        let sql = format!(
            "SELECT id, title FROM node WHERE {} AND {} AND LOWER(title) IN ({})",
            crate::db::schema::is_a_sql("node_type", &[crate::models::CoreNodeType::Collection]),
            crate::governance::participates_sql(""),
            placeholders.join(", ")
        );

        let params: Vec<libsql::Value> = normalized
            .iter()
            .map(|n| libsql::Value::Text(n.clone()))
            .collect();
        // Collect the matched (id, title) pairs and drop the cursor before the
        // per-row `get_node` calls check out a second reader connection — see
        // `ReadRows` in `connections.rs`.
        let mut matches: Vec<(String, Option<String>)> = Vec::new();
        {
            let mut rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to batch search collections by names")?;

            while let Some(row) = rows.next().await? {
                matches.push((row.get(0)?, row.get(1)?));
            }
        }

        let mut collections = HashMap::new();
        for (id, title) in matches {
            if let Ok(Some(node)) = self.get_node(&id).await {
                let key = title.unwrap_or_default().to_ascii_lowercase();
                collections.insert(key, node);
            }
        }

        Ok(collections)
    }

    pub async fn get_collection_members_recursive(
        &self,
        collection_id: &str,
        include_archived: bool,
    ) -> Result<Vec<String>> {
        // Get all collections in the subtree using WITH RECURSIVE.
        //
        // collection hierarchy is built from `member_of` edges (a
        // sub-collection is a member_of its parent), NOT `has_child` — the old
        // recursive arm followed `has_child` and so matched nothing, leaving
        // `coll_subtree` as just the seed and silently dropping every
        // sub-collection's members. member_of stores in_node = member/child,
        // out_node = collection/parent, so we descend parent→child by joining on
        // `r.out_node = cs.node_id` and taking `r.in_node`, restricted to
        // collection children (a content member isn't a sub-collection). A depth
        // cap bounds traversal in case a cycle slips in.
        //
        // An archived node participates in no list (ADR-087 §2): an archived
        // member is left out, and an archived sub-collection is not descended
        // into, unless the caller opted in.
        let mut rows = self
            .read()
            .await?
            .query(
                &collection_members_recursive_sql(include_archived),
                libsql::params![collection_id.to_string()],
            )
            .await
            .context("Failed to get recursive collection members")?;

        let mut member_ids: Vec<String> = Vec::new();
        while let Some(row) = rows.next().await? {
            member_ids.push(row.get(0)?);
        }

        member_ids.sort();
        member_ids.dedup();
        Ok(member_ids)
    }

    /// Every collection's name and description, sorted by name. The
    /// description is `None` when the collection has none.
    ///
    /// Only a text value is read as a description. Nothing type-checks a text
    /// field on write, and reading a stored number or boolean as a `String`
    /// panics in the driver rather than returning an error.
    pub async fn get_all_collection_descriptions(&self) -> Result<Vec<(String, Option<String>)>> {
        let mut rows = self
            .read()
            .await?
            .query(
                &format!(
                    "SELECT content, \
                     CASE WHEN json_type(properties, '$.collection.description') = 'text' \
                          THEN json_extract(properties, '$.collection.description') END \
                     FROM node WHERE {} AND {} ORDER BY content ASC",
                    crate::db::schema::is_a_sql(
                        "node_type",
                        &[crate::models::CoreNodeType::Collection]
                    ),
                    crate::governance::participates_sql("")
                ),
                (),
            )
            .await
            .context("Failed to get all collection descriptions")?;

        let mut collections = Vec::new();
        while let Some(row) = rows.next().await? {
            collections.push((row.get(0)?, row.get(1)?));
        }
        Ok(collections)
    }

    pub async fn get_all_collections_with_member_counts(
        &self,
    ) -> Result<Vec<(Node, usize, Vec<String>)>> {
        let collections = self.get_all_collections().await?;
        if collections.is_empty() {
            return Ok(vec![]);
        }

        // Count CONTENT members per collection. This count drives the sidebar's
        // member badge AND its empty-collection pruning, so it must match what the
        // collection viewer actually lists — user-authored content only. Counting
        // raw `member_of` edges instead let a collection whose only members are the
        // person roster (or other system nodes) report a non-zero count, show in the
        // sidebar, then open empty because the viewer filters those members out.
        //
        // The excluded types mirror the frontend's NON_CONTENT_NODE_TYPES
        // (collections.svelte.ts): `person`/`schema`/`database-settings` are
        // system/definition nodes, `collection` members are shown in the tree
        // itself, and `horizontal-line` is a decorative divider. Keep the two lists
        // in sync. Each covers its subtypes: a member of a type extending
        // `person` is no more content than a person is. An archived member is
        // in no list, so it isn't counted either (ADR-087 §2).
        let participates = crate::governance::participates_sql("n");
        let is_content = crate::db::schema::is_not_a_sql(
            "n.node_type",
            &[
                crate::models::CoreNodeType::Schema,
                crate::models::CoreNodeType::Person,
                crate::models::CoreNodeType::DatabaseSettings,
                crate::models::CoreNodeType::Collection,
                crate::models::CoreNodeType::HorizontalLine,
            ],
        );
        let mut rows = self
            .read()
            .await?
            .query(
                &format!(
                    "SELECT r.out_node, COUNT(*) \
             FROM relationship r \
             JOIN node n ON n.id = r.in_node \
             WHERE r.relationship_type = 'member_of' \
               AND {is_content} \
               AND {participates} \
             GROUP BY r.out_node"
                ),
                (),
            )
            .await
            .context("Failed to get member counts")?;

        let mut count_map: HashMap<String, usize> = HashMap::new();
        while let Some(row) = rows.next().await? {
            let coll_id: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            count_map.insert(coll_id, count as usize);
        }

        // Get collection-to-collection hierarchy edges
        let mut rows2 = self
            .read()
            .await?
            .query(
                &format!(
                    "SELECT r.in_node, r.out_node FROM relationship r \
                     JOIN node n1 ON n1.id = r.in_node JOIN node n2 ON n2.id = r.out_node \
                     WHERE r.relationship_type = 'member_of' AND {} AND {}",
                    crate::db::schema::is_a_sql(
                        "n1.node_type",
                        &[crate::models::CoreNodeType::Collection]
                    ),
                    crate::db::schema::is_a_sql(
                        "n2.node_type",
                        &[crate::models::CoreNodeType::Collection]
                    )
                ),
                (),
            )
            .await
            .context("Failed to get collection hierarchy")?;

        let mut parent_map: HashMap<String, Vec<String>> = HashMap::new();
        while let Some(row) = rows2.next().await? {
            let child: String = row.get(0)?;
            let parent: String = row.get(1)?;
            parent_map.entry(child).or_default().push(parent);
        }

        Ok(collections
            .into_iter()
            .map(|node| {
                let count = count_map.get(&node.id).copied().unwrap_or(0);
                let parents = parent_map.get(&node.id).cloned().unwrap_or_default();
                (node, count, parents)
            })
            .collect())
    }

    async fn get_all_collections(&self) -> Result<Vec<Node>> {
        self.query_nodes_from_sql(
            &format!(
                "SELECT * FROM node WHERE {} AND {} ORDER BY content ASC",
                crate::db::schema::is_a_sql(
                    "node_type",
                    &[crate::models::CoreNodeType::Collection]
                ),
                crate::governance::participates_sql("")
            ),
            (),
        )
        .await
    }

    /// Bulk-create `has_child` edges (parent → child) in ONE transaction, for a
    /// batched attach of hierarchy edges written elsewhere. Each tuple is
    /// `(parent, child, order)` where `order` is the sender's sibling order;
    /// `get_children` sorts by `json_extract(properties, '$.order')` ASC, so a
    /// fresh parent's children reproduce that order exactly.
    ///
    /// Idempotent and safe for a from-scratch batch: a child that ALREADY has a
    /// parent `has_child` edge is skipped (a node has at most one parent), so this
    /// only ever attaches genuinely-unparented children — it never re-parents.
    /// An edge that would close a `has_child` loop (the child is the parent or
    /// one of its ancestors, counting edges earlier in the same batch) is
    /// skipped like an already-parented child.
    /// Direction matches `move_node`/`get_children`: `in_node = parent, out_node =
    /// child`. Returns the edges actually inserted, so the caller can emit one
    /// `RelationshipCreated` per edge, and the `(parent, child)` pairs skipped
    /// for closing a loop.
    pub async fn bulk_create_has_child(
        &self,
        edges: &[(String, String, f64)],
    ) -> Result<BulkHasChildOutcome> {
        if edges.is_empty() {
            return Ok(BulkHasChildOutcome::default());
        }

        // ADR-059 §2 (reparent side): this bulk attach path must not give a
        // `has_child` parent to a node that holds a `member_of` edge — symmetric
        // with the forward guard on `bulk_add_to_collections`. Run under the
        // write guard (it reads through reader connections, so it doesn't
        // re-enter it), so no other writer can invalidate it before the
        // INSERTs. See `assert_may_gain_parent`.
        let db = self.write().await;
        let pairs: Vec<(&str, &str)> = edges
            .iter()
            .map(|(parent, child, _)| (parent.as_str(), child.as_str()))
            .collect();
        self.assert_may_gain_parent(&pairs).await?;

        let now = Utc::now().to_rfc3339();
        let tx = db
            .transaction()
            .await
            .context("Failed to begin bulk has_child transaction")?;

        let mut created = Vec::with_capacity(edges.len());
        let mut skipped_cycles = Vec::new();
        for (parent, child, order) in edges {
            // A node has at most one parent — skip if this child is already parented
            // (idempotent re-run; never re-parent a child that landed via another path).
            let mut rows = tx
                .query(
                    "SELECT 1 FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child' LIMIT 1",
                    libsql::params![child.clone()],
                )
                .await
                .context("Failed to check existing parent edge")?;
            if rows.next().await?.is_some() {
                continue;
            }

            // Skip an edge that would make the child its own ancestor. Read
            // through `tx`, so an edge inserted earlier in this batch counts.
            // Only the cycle refusal skips; any other error (a busy or
            // corrupt database) fails the batch.
            if let Err(e) = Self::validate_no_cycle_on_conn(&tx, parent, child).await {
                let is_cycle = e
                    .downcast_ref::<super::TreeInvariantViolation>()
                    .is_some_and(|v| v.rule == super::TreeInvariantRule::Cycle);
                if !is_cycle {
                    return Err(e);
                }
                tracing::warn!(
                    parent_id = %parent,
                    child_id = %child,
                    "bulk_create_has_child: skipping has_child edge that would close a loop"
                );
                skipped_cycles.push((parent.clone(), child.clone()));
                continue;
            }

            let rel_id = uuid::Uuid::new_v4().to_string();
            let props = serde_json::json!({ "order": order }).to_string();
            tx.execute(
                "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
                libsql::params![rel_id, parent.clone(), child.clone(), props, now.clone(), now.clone()],
            )
            .await
            .context("Failed to insert has_child edge")?;
            created.push((parent.clone(), child.clone(), *order));
        }

        tx.commit()
            .await
            .context("Failed to commit bulk has_child")?;
        Ok(BulkHasChildOutcome {
            created,
            skipped_cycles,
        })
    }

    /// The subset of `ids` whose node is a `collection`, chunked under SQLite's
    /// bound-parameter ceiling. Used to limit the cycle check in
    /// `bulk_add_to_collections` to members that can actually form a hierarchy.
    async fn collection_typed_ids(&self, ids: &[&str]) -> Result<HashSet<String>> {
        let mut set = HashSet::new();
        if ids.is_empty() {
            return Ok(set);
        }
        let mut unique: Vec<&str> = ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        const ID_CHUNK: usize = 900;
        for chunk in unique.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let sql = format!(
                "SELECT id FROM node WHERE {} AND id IN ({})",
                crate::db::schema::is_a_sql(
                    "node_type",
                    &[crate::models::CoreNodeType::Collection]
                ),
                placeholders.join(", ")
            );
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.to_string()))
                .collect();
            let mut rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to fetch collection-typed members")?;
            while let Some(row) = rows.next().await? {
                set.insert(row.get::<String>(0)?);
            }
        }
        Ok(set)
    }

    /// Whether adding `member member_of collection` would make a collection a
    /// descendant of itself, evaluated against `tx` so it sees edges inserted
    /// earlier in the same transaction. Mirrors the store's
    /// `validate_no_member_of_cycle` walk but returns a bool for the bulk
    /// skip-and-continue path instead of raising.
    async fn bulk_edge_would_cycle(
        tx: &libsql::Transaction,
        member: &str,
        collection: &str,
    ) -> Result<bool> {
        if member == collection {
            return Ok(true);
        }
        let mut rows = tx
            .query(
                nodes::MEMBER_OF_CYCLE_SQL,
                libsql::params![member.to_string(), collection.to_string()],
            )
            .await
            .context("Failed to check for member_of cycle in bulk add")?;
        Ok(rows.next().await?.is_some())
    }

    /// Bulk-insert `member_of` edges, returning the edges actually created
    /// (skipping existing ones) as `(rel_id, node_id, collection_id, order)`.
    /// Emits no events; callers whose writes must reach event subscribers use
    /// [`crate::services::NodeService::bulk_add_to_collections_notify`].
    pub async fn bulk_add_to_collections(
        &self,
        memberships: &[(String, String)],
    ) -> Result<Vec<(String, String, String, f64)>> {
        if memberships.is_empty() {
            return Ok(Vec::new());
        }

        let member_ids: Vec<&str> = memberships
            .iter()
            .map(|(node_id, _)| node_id.as_str())
            .collect();
        self.assert_root_only_membership(&member_ids).await?;

        // Which members are themselves collections. Only a collection can be filed
        // such that it becomes a descendant of itself (a collection-hierarchy
        // cycle) — an ordinary content member has no `member_of` descendants — so
        // the per-edge cycle check below is paid only for these. The per-row path
        // (`create_relationship`) runs this guard; this bulk path historically did
        // not, letting a cyclic collection pair be written straight through.
        let collection_members = self.collection_typed_ids(&member_ids).await?;

        let start = std::time::Instant::now();

        // Group by collection to calculate orders correctly
        let mut by_collection: HashMap<&str, Vec<&str>> = HashMap::new();
        for (node_id, collection_id) in memberships {
            by_collection
                .entry(collection_id.as_str())
                .or_default()
                .push(node_id.as_str());
        }

        // Current max `member_of` order per target collection, read in ONE
        // round trip rather than one per collection. This runs under the write
        // guard (the orders written below are computed from it), so every extra
        // round trip here is time no other writer in the daemon can use.
        //
        // Matches `get_next_order_for_relationship`'s semantics exactly:
        // `MAX()` skips NULL orders, so a collection whose edges all carry a
        // NULL order yields a group with a NULL max — the same "present but
        // unordered" case its `unwrap_or(0.0)` handles — while a collection
        // with no edges at all produces no group, the `None` case.
        let collection_ids: Vec<&str> = by_collection.keys().copied().collect();
        let mut max_order: HashMap<&str, Option<f64>> = HashMap::new();
        // Chunk under SQLite's compiled SQLITE_MAX_VARIABLE_NUMBER (32766).
        const ID_CHUNK: usize = 900;

        let db = self.write().await;

        for chunk in collection_ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let sql = format!(
                "SELECT out_node, MAX(json_extract(properties, '$.order')) FROM relationship \
                 WHERE out_node IN ({}) AND relationship_type = 'member_of' \
                 GROUP BY out_node",
                placeholders.join(", ")
            );
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.to_string()))
                .collect();
            let mut rows = db
                .query(&sql, params)
                .await
                .context("Failed to read existing member orders")?;
            while let Some(row) = rows.next().await? {
                let collection_id: String = row.get(0)?;
                let ord = edge_order(&row, 1)?;
                // Re-borrow the caller's `&str` key so the map stays borrow-free.
                if let Some(key) = chunk.iter().find(|id| **id == collection_id) {
                    max_order.insert(key, ord);
                }
            }
        }

        let mut ordered: Vec<(String, String, f64)> = Vec::with_capacity(memberships.len());
        for (collection_id, node_ids) in &by_collection {
            // Present-with-NULL-order counts as 0.0; absent stays None, so an
            // empty collection starts a fresh sequence.
            let last_order = max_order.get(collection_id).map(|ord| ord.unwrap_or(0.0));
            let base_order = FractionalOrderCalculator::calculate_order(last_order, None);
            for (i, node_id) in node_ids.iter().enumerate() {
                ordered.push((
                    node_id.to_string(),
                    collection_id.to_string(),
                    base_order + i as f64,
                ));
            }
        }

        let now = Utc::now().to_rfc3339();
        let tx = db
            .transaction()
            .await
            .context("Failed to begin bulk add transaction")?;

        let mut created: Vec<(String, String, String, f64)> = Vec::new();
        for (node_id, collection_id, order) in &ordered {
            // Skip a collection-membership edge that would make a collection a
            // descendant of itself. Checked against the transaction so it also
            // catches a cycle closed by an edge inserted earlier in this same
            // batch, not only one already committed. Skipping (rather than failing
            // the batch) is the correct resolution: the cyclic edge must never
            // land, while the batch's valid edges still persist.
            if collection_members.contains(node_id.as_str())
                && Self::bulk_edge_would_cycle(&tx, node_id, collection_id).await?
            {
                tracing::warn!(
                    member = %node_id,
                    collection = %collection_id,
                    "bulk_add_to_collections: skipping member_of edge that would create a collection-hierarchy cycle"
                );
                continue;
            }

            let mut rows = tx.query(
                "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'member_of' LIMIT 1",
                libsql::params![node_id.clone(), collection_id.clone()],
            ).await.context("Failed to check existing membership")?;

            if rows.next().await?.is_some() {
                continue;
            }

            let rel_id = uuid::Uuid::new_v4().to_string();
            let props = serde_json::json!({"order": order}).to_string();
            tx.execute(
                "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'member_of', 'has_member', ?4, 1, ?5, ?6)",
                libsql::params![rel_id.clone(), node_id.clone(), collection_id.clone(), props, now.clone(), now.clone()],
            ).await.context("Failed to insert membership")?;
            created.push((rel_id, node_id.clone(), collection_id.clone(), *order));
        }

        tx.commit().await.context("Failed to commit bulk add")?;

        tracing::debug!(
            "bulk_add_to_collections: {} memberships in {:?}",
            created.len(),
            start.elapsed()
        );

        Ok(created)
    }

    pub async fn bulk_create_mentions(&self, mentions: &[(String, String)]) -> Result<usize> {
        if mentions.is_empty() {
            return Ok(0);
        }

        let start = std::time::Instant::now();
        let candidate: Vec<_> = mentions.iter().filter(|(s, t)| s != t).collect();
        let candidate_len = candidate.len();
        if candidate_len == 0 {
            return Ok(0);
        }

        // a mention edge is FK-constrained — `relationship.in_node` /
        // `out_node` are `NOT NULL REFERENCES node(id)` with `PRAGMA foreign_keys
        // = ON` — so a mention to a NON-EXISTENT node (a dangling `[[link]]` to a
        // doc that wasn't imported, a typo, or an external ref) is an FK violation
        // on INSERT. Previously all mentions were inserted in ONE transaction with
        // `?`-propagation, so a single dangling link rolled back the WHOLE batch
        // and the import created ZERO cross-references. Pre-filter to pairs whose
        // BOTH endpoints exist; dangling links are skipped (and logged), never
        // fatal. An ai-chat target is dropped the same way: nothing may
        // reference a chat (ADR-061 §8; see
        // `NodeService::refuse_ai_chat_target`, the single-edge counterpart).
        let mut endpoints: std::collections::HashSet<String> = std::collections::HashSet::new();
        for m in &candidate {
            endpoints.insert(m.0.clone());
            endpoints.insert(m.1.clone());
        }
        let endpoint_ids: Vec<String> = endpoints.into_iter().collect();
        // Chunk the `IN (...)` under SQLite's compiled SQLITE_MAX_VARIABLE_NUMBER (32766).
        const ID_CHUNK: usize = 900;
        let mut existing: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut ai_chats: std::collections::HashSet<String> = std::collections::HashSet::new();
        for chunk in endpoint_ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            // Whether an endpoint may be referenced is resolved through its
            // type's chain, as the single-edge refusal resolves it.
            let sql = format!(
                "SELECT id, {} FROM node WHERE id IN ({})",
                crate::db::schema::is_a_sql(
                    "node_type",
                    &crate::models::CoreNodeType::unreferenceable()
                ),
                placeholders.join(", ")
            );
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            let mut rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to check mention endpoints")?;
            while let Some(row) = rows.next().await? {
                let id: String = row.get(0)?;
                let is_chat: i64 = row.get(1)?;
                if is_chat != 0 {
                    ai_chats.insert(id.clone());
                }
                existing.insert(id);
            }
        }

        let valid_mentions: Vec<_> = candidate
            .into_iter()
            .filter(|m| {
                existing.contains(m.0.as_str())
                    && existing.contains(m.1.as_str())
                    && !ai_chats.contains(m.1.as_str())
            })
            .collect();
        let skipped = candidate_len - valid_mentions.len();
        if skipped > 0 {
            tracing::warn!(
                "bulk_create_mentions: skipped {} mention(s) with a missing (dangling [[link]]) or ai-chat target; keeping {} valid",
                skipped,
                valid_mentions.len()
            );
        }
        if valid_mentions.is_empty() {
            return Ok(0);
        }

        let now = Utc::now().to_rfc3339();
        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin bulk mentions transaction")?;

        let mut created = 0;
        for (source_id, target_id) in &valid_mentions {
            let mut rows = tx.query(
                "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'mentions' LIMIT 1",
                libsql::params![source_id.clone().to_string(), target_id.clone().to_string()],
            ).await.context("Failed to check existing mention")?;

            if rows.next().await?.is_some() {
                continue;
            }

            let rel_id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'mentions', 'mentioned_by', '{}', 1, ?4, ?5)",
                libsql::params![rel_id, source_id.clone().to_string(), target_id.clone().to_string(), now.clone(), now.clone()],
            ).await.context("Failed to insert mention")?;
            created += 1;
        }

        tx.commit()
            .await
            .context("Failed to commit bulk mentions")?;

        tracing::debug!(
            "bulk_create_mentions: {} mentions in {:?}",
            created,
            start.elapsed()
        );

        Ok(created)
    }

    pub async fn check_relationship_exists(&self, source_id: &str, rel_type: &str) -> Result<i64> {
        let mut rows = self.read().await?.query(
            "SELECT COUNT(*) as cnt FROM relationship WHERE in_node = ?1 AND relationship_type = ?2",
            libsql::params![source_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to check relationship existence")?;
        let row = rows
            .next()
            .await
            .context("No row returned")?
            .ok_or_else(|| anyhow::anyhow!("Empty result for relationship count"))?;
        Ok(row.get::<i64>(0).unwrap_or(0))
    }

    /// Inbound counterpart to [`Self::check_relationship_exists`]: the
    /// distinct node types of every source with a `rel_type` edge INTO
    /// `target_id` (`out_node = target_id`). Types rather than a count
    /// because the store keys an edge on `relationship_type` alone — two
    /// schemas declaring the same forward name toward the same target share
    /// it — so the caller narrows by the declared source type.
    pub async fn get_inbound_relationship_source_types(
        &self,
        target_id: &str,
        rel_type: &str,
    ) -> Result<Vec<String>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT DISTINCT n.node_type FROM node n JOIN relationship r ON r.in_node = n.id \
                 WHERE r.out_node = ?1 AND r.relationship_type = ?2",
                libsql::params![target_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to get inbound relationship source types")?;
        let mut types = Vec::new();
        while let Some(row) = rows.next().await? {
            types.push(row.get::<String>(0)?);
        }
        Ok(types)
    }

    /// Non-tx counterpart to [`Self::get_relationship_edges_into_target_in_tx`]:
    /// `(source id, source node type)` for every `rel_type` edge into
    /// `target_id`. Per edge rather than
    /// [`Self::get_inbound_relationship_source_types`]'s distinct types, for a
    /// caller that must count the qualifying edges, not just detect one.
    pub async fn get_relationship_sources_into_target(
        &self,
        target_id: &str,
        rel_type: &str,
    ) -> Result<Vec<(String, String)>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT n.id, n.node_type FROM node n JOIN relationship r ON r.in_node = n.id \
                 WHERE r.out_node = ?1 AND r.relationship_type = ?2",
                libsql::params![target_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to get inbound relationship sources")?;
        let mut sources = Vec::new();
        while let Some(row) = rows.next().await? {
            sources.push((row.get::<String>(0)?, row.get::<String>(1)?));
        }
        Ok(sources)
    }

    pub async fn relationship_exists(
        &self,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
    ) -> Result<bool> {
        let mut rows = self.read().await?.query(
            "SELECT 1 FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3 LIMIT 1",
            libsql::params![source_id.to_string(), target_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to check relationship existence")?;
        Ok(rows.next().await?.is_some())
    }

    pub async fn create_generic_relationship(
        &self,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
        reverse_name: Option<&str>,
        properties: &serde_json::Value,
    ) -> Result<String> {
        // ADR-059 §2 applies to a `member_of` edge no matter which API builds it.
        // This generic path carries `member_of` whenever a caller supplies an
        // explicit `order` — `NodeService::create_relationship`'s non-auto-order
        // fork, the play `add_relationship` action, and the CLI
        // `relationship create --edge-data` — so it must be gated too. (Auto-order
        // `member_of` goes through `add_to_collection` instead; both are guarded.)
        // Explicit-order `has_child` reaches here likewise, so it carries the
        // same tree guards as `move_node` and `append_child_edge`. They run
        // under the write guard (they read through reader connections), so no
        // other writer can invalidate them before the INSERT.
        super::refuse_author_link(rel_type)?;
        let db = self.write().await;
        match rel_type {
            "member_of" => self.assert_root_only_membership(&[source_id]).await?,
            "has_child" => {
                self.validate_no_cycle(source_id, target_id).await?;
                self.assert_may_gain_parent(&[(source_id, target_id)])
                    .await?;
            }
            _ => {}
        }
        let now = chrono::Utc::now().to_rfc3339();
        let rel_id = uuid::Uuid::new_v4().to_string();
        let props_json = serde_json::to_string(properties).unwrap_or_else(|_| "{}".to_string());
        // Dynamic `rel_type`; see the `_in_tx` twin for why a declared
        // relationship's reverse name is passed in while a built-in's is
        // derived in SQL.
        let sql = format!(
            "INSERT OR IGNORE INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
             VALUES (?1, ?2, ?3, ?4, COALESCE(?8, {}), ?5, 1, ?6, ?7)",
            builtin_reverse_name_sql("?4")
        );
        db.execute(
            &sql,
            libsql::params![
                rel_id.clone(),
                source_id.to_string(),
                target_id.to_string(),
                rel_type.to_string(),
                props_json,
                now.clone(),
                now,
                reverse_name.map(str::to_string)
            ],
        )
        .await
        .context("Failed to create generic relationship")?;
        Ok(rel_id)
    }

    pub async fn get_relationship_id(
        &self,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
    ) -> Result<Option<String>> {
        let mut rows = self.read().await?.query(
            "SELECT id FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3 LIMIT 1",
            libsql::params![source_id.to_string(), target_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to get relationship ID")?;
        if let Some(row) = rows.next().await? {
            Ok(Some(row.get::<String>(0)?))
        } else {
            Ok(None)
        }
    }

    /// Fetch a single relationship edge (with its properties) by endpoints and type.
    ///
    /// Complements `get_relationship_id` when the caller needs the edge's stored
    /// properties (e.g. the `order` carried on a `member_of` edge), not just
    /// its id. Returns `None` when no such edge exists.
    pub async fn get_relationship_record(
        &self,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
    ) -> Result<Option<RelationshipRecord>> {
        let mut rows = self.read().await?.query(
            "SELECT id, in_node, out_node, relationship_type, properties FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3 LIMIT 1",
            libsql::params![source_id.to_string(), target_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to get relationship record")?;
        if let Some(row) = rows.next().await? {
            Ok(Some(Self::row_to_relationship(&row)?))
        } else {
            Ok(None)
        }
    }

    pub async fn delete_generic_relationship(
        &self,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
    ) -> Result<()> {
        // See the `_in_tx` twin. Read under the write guard, so no other
        // writer changes the node's type before the delete.
        super::refuse_author_link(rel_type)?;
        let db = self.write().await;
        if rel_type == "has_child" {
            self.assert_node_may_be_root(target_id).await?;
        }
        db.execute(
            "DELETE FROM relationship WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3",
            libsql::params![source_id.to_string(), target_id.to_string(), rel_type.to_string()],
        ).await.context("Failed to delete relationship")?;
        Ok(())
    }

    /// Replace the stored `properties` JSON on a single relationship edge.
    ///
    /// Targets the edge identified by (`source_id` = `in_node`, `target_id` =
    /// `out_node`, `rel_type`) and overwrites its `properties` column wholesale
    /// (edge attributes are a small self-contained blob; callers that want a
    /// merge read-modify-write at a higher layer). Bumps `version` and
    /// `modified_at` so the change participates in sync like any other edge
    /// write. Returns the edge id when a row was updated, or `None` when no such
    /// edge exists (so the caller can surface a not-found rather than silently
    /// succeeding on a no-op UPDATE).
    pub async fn update_relationship_properties(
        &self,
        source_id: &str,
        target_id: &str,
        rel_type: &str,
        properties: &serde_json::Value,
    ) -> Result<Option<String>> {
        super::refuse_author_link(rel_type)?;
        let rel_id = self
            .get_relationship_id(source_id, target_id, rel_type)
            .await?;
        let Some(rel_id) = rel_id else {
            return Ok(None);
        };
        let now = chrono::Utc::now().to_rfc3339();
        let props_json = serde_json::to_string(properties).unwrap_or_else(|_| "{}".to_string());
        self.write()
            .await
            .execute(
                "UPDATE relationship SET properties = ?1, version = version + 1, modified_at = ?2 WHERE id = ?3",
                libsql::params![props_json, now, rel_id.clone()],
            )
            .await
            .context("Failed to update relationship properties")?;
        Ok(Some(rel_id))
    }

    pub async fn get_nodes_by_relationship(
        &self,
        node_id: &str,
        rel_type: &str,
        direction: &str,
    ) -> Result<Vec<Node>> {
        let sql = match direction {
            "out" => "SELECT n.* FROM node n JOIN relationship r ON r.out_node = n.id WHERE r.in_node = ?1 AND r.relationship_type = ?2",
            "in" => "SELECT n.* FROM node n JOIN relationship r ON r.in_node = n.id WHERE r.out_node = ?1 AND r.relationship_type = ?2",
            _ => return Err(anyhow::anyhow!("Invalid direction: {}", direction)),
        };
        let mut rows = self
            .read()
            .await?
            .query(
                sql,
                libsql::params![node_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to get related nodes")?;
        let mut nodes = Vec::new();
        while let Some(row) = rows.next().await? {
            nodes.push(Self::row_to_node(&row)?);
        }
        Ok(nodes)
    }

    /// Like [`get_nodes_by_relationship`](Self::get_nodes_by_relationship), but
    /// returns each edge's stored `properties` JSON alongside the related node.
    ///
    /// The plain `get_nodes_by_relationship` selects only node columns (`SELECT
    /// n.*`) and drops the edge data on the `relationship` row. The relationship
    /// viewer needs the edge attributes — a Task→Person
    /// `assigned_to` edge might carry `role`/`assigned_at` — so this also selects
    /// `r.properties`. `n.*` expands to the nine `node` columns (indices 0-8,
    /// matching [`row_to_node`](Self::row_to_node)); the trailing `r.properties`
    /// is column 9. Returns `(node, edge_properties)` pairs.
    pub async fn get_related_nodes_with_edges(
        &self,
        node_id: &str,
        rel_type: &str,
        direction: &str,
    ) -> Result<Vec<(Node, serde_json::Value)>> {
        let sql = match direction {
            "out" => "SELECT n.*, r.properties FROM node n JOIN relationship r ON r.out_node = n.id WHERE r.in_node = ?1 AND r.relationship_type = ?2",
            "in" => "SELECT n.*, r.properties FROM node n JOIN relationship r ON r.in_node = n.id WHERE r.out_node = ?1 AND r.relationship_type = ?2",
            _ => return Err(anyhow::anyhow!("Invalid direction: {}", direction)),
        };
        let mut rows = self
            .read()
            .await?
            .query(
                sql,
                libsql::params![node_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to get related nodes with edges")?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = Self::row_to_node(&row)?;
            let props_str: String = row.get(9)?;
            let properties: serde_json::Value =
                serde_json::from_str(&props_str).unwrap_or_else(|_| serde_json::json!({}));
            out.push((node, properties));
        }
        Ok(out)
    }

    /// The edges of the given relationship types that leave the `has_child`
    /// children of `parent_id`, in the order they were created, each as
    /// `(child id, relationship type, target node, edge properties)`.
    ///
    /// One read for a whole conversation: a chat's messages are its children,
    /// and what each message wrote, looked up or asked to delete is on edges
    /// from it (ADR-088 §3).
    pub async fn get_child_edges(
        &self,
        parent_id: &str,
        rel_types: &[&str],
    ) -> Result<Vec<(String, String, Node, serde_json::Value)>> {
        if rel_types.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders: Vec<String> = (2..rel_types.len() + 2).map(|i| format!("?{i}")).collect();
        // `n.*` is the nine `node` columns (indices 0-8, as `row_to_node`
        // reads them); the edge's columns follow.
        let sql = format!(
            "SELECT n.*, e.in_node, e.relationship_type, e.properties \
             FROM relationship c \
             JOIN relationship e ON e.in_node = c.out_node \
             JOIN node n ON n.id = e.out_node \
             WHERE c.in_node = ?1 AND c.relationship_type = 'has_child' \
               AND e.relationship_type IN ({}) \
             ORDER BY e.rowid ASC",
            placeholders.join(", ")
        );
        let params: Vec<libsql::Value> = std::iter::once(parent_id)
            .chain(rel_types.iter().copied())
            .map(|value| libsql::Value::Text(value.to_string()))
            .collect();
        let mut rows = self
            .read()
            .await?
            .query(&sql, params)
            .await
            .context("Failed to get the edges of a node's children")?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = Self::row_to_node(&row)?;
            let source: String = row.get(9)?;
            let rel_type: String = row.get(10)?;
            let props_str: String = row.get(11)?;
            let properties: serde_json::Value =
                serde_json::from_str(&props_str).unwrap_or_else(|_| serde_json::json!({}));
            out.push((source, rel_type, node, properties));
        }
        Ok(out)
    }

    pub async fn get_relationship_orders(
        &self,
        node_id: &str,
        rel_type: &str,
        direction: &str,
    ) -> Result<Vec<Option<f64>>> {
        let filter_col = if direction == "in_node" {
            "in_node"
        } else {
            "out_node"
        };
        let sql = format!(
            "SELECT json_extract(properties, '$.order') as ord FROM relationship WHERE {} = ?1 AND relationship_type = ?2 ORDER BY json_extract(properties, '$.order') ASC",
            filter_col
        );
        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![node_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to get relationship orders")?;
        let mut orders = Vec::new();
        while let Some(row) = rows.next().await? {
            let order = edge_order(&row, 0).ok().flatten();
            orders.push(order);
        }
        Ok(orders)
    }

    pub async fn get_relationship_count(
        &self,
        node_id: &str,
        rel_type: &str,
        direction: &str,
    ) -> Result<usize> {
        let filter_col = if direction == "in_node" {
            "in_node"
        } else {
            "out_node"
        };
        let sql = format!(
            "SELECT COUNT(*) FROM relationship WHERE {} = ?1 AND relationship_type = ?2",
            filter_col
        );
        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![node_id.to_string(), rel_type.to_string()],
            )
            .await
            .context("Failed to count relationships")?;
        let row = rows
            .next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("No count result"))?;
        Ok(row.get::<i64>(0).unwrap_or(0) as usize)
    }

    // ========================================================================
    // Schema relationship declarations (issue: table-backed declarations)
    //
    // A declaration is a `relationship` row between two SCHEMA nodes:
    // in_node = declaring schema, out_node = target schema (or the declaring
    // schema itself when there is no target schema: an untyped declaration,
    // or one that targets schema nodes — see `declaration_out_node`),
    // relationship_type = the declared name, and the full `SchemaRelationship`
    // serialized in the row's `properties`. The `properties` JSON is the
    // authoritative declaration; the endpoints exist for FK integrity and
    // indexed lookup. These four methods are the ONLY paths that read or write
    // declaration rows — every consumer goes through them (usually indirectly,
    // via the hydrated `SchemaNode.relationships`).
    // ========================================================================

    /// Parse a declaration row's stored `properties` into a `SchemaRelationship`.
    ///
    /// A malformed row is a bug (only `set_schema_declarations` writes these),
    /// so it is surfaced loudly via `tracing::warn` and skipped rather than
    /// silently defaulted — the historical `.ok()`-swallowing on the JSON read
    /// path is exactly what this storage model replaces.
    fn parse_declaration_row(schema_id: &str, props_json: &str) -> Option<SchemaRelationship> {
        match serde_json::from_str::<SchemaRelationship>(props_json) {
            Ok(rel) => Some(rel),
            Err(e) => {
                tracing::warn!(
                    schema = %schema_id,
                    error = %e,
                    "skipping malformed schema relationship declaration row"
                );
                None
            }
        }
    }

    /// All relationship declarations made BY `schema_id`, in declaration order.
    /// Every `extends` edge in the database, as child schema id → parent.
    ///
    /// One query rather than a walk: chain resolution needs to answer "who is
    /// this schema's parent?" repeatedly, and the accessors are `async` while
    /// the walk is not. The map holds one entry per *extending* schema, so it
    /// is empty until something declares `extends` and small thereafter —
    /// extension is a rare, administrative act.
    ///
    /// Reads `in_node`/`out_node` directly rather than parsing the declaration
    /// JSON: the columns are indexed, and they are what the closure queries
    /// below walk, so a disagreement between the two would be a bug this
    /// avoids having to detect.
    pub async fn get_extends_parent_map(&self) -> Result<HashMap<String, String>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT in_node, out_node FROM relationship WHERE relationship_type = ?1",
                libsql::params![crate::models::schema::EXTENDS_RELATIONSHIP],
            )
            .await
            .context("Failed to load extends edges")?;

        let mut map = HashMap::new();
        while let Some(row) = rows.next().await? {
            let child: String = row.get(0)?;
            let parent: String = row.get(1)?;
            map.insert(child, parent);
        }
        Ok(map)
    }

    /// `_in_tx` twin of [`Self::get_extends_parent_map`], for a caller inside
    /// a write transaction (`get_effective_field_values_in_tx`, which walks
    /// each instance's chain to resolve its buckets). Same query, on the
    /// transaction's own connection.
    pub(crate) async fn get_extends_parent_map_in_tx(
        tx: &Tx<'_>,
    ) -> Result<HashMap<String, String>> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT in_node, out_node FROM relationship WHERE relationship_type = ?1",
                libsql::params![crate::models::schema::EXTENDS_RELATIONSHIP],
            )
            .await
            .context("Failed to load extends edges in transaction")?;

        let mut map = HashMap::new();
        while let Some(row) = rows.next().await? {
            let child: String = row.get(0)?;
            let parent: String = row.get(1)?;
            map.insert(child, parent);
        }
        Ok(map)
    }

    /// Whether any `extends` edge exists at all.
    ///
    /// The guard on the query engine's hot path: `extends` is rare and absent
    /// entirely until a schema declares one, so this single indexed lookup
    /// lets every query in an unextended database skip closure resolution.
    pub async fn has_any_extends_edge(&self) -> Result<bool> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT 1 FROM relationship WHERE relationship_type = ?1 LIMIT 1",
                libsql::params![crate::models::schema::EXTENDS_RELATIONSHIP],
            )
            .await
            .context("Failed to check for extends edges")?;

        Ok(rows.next().await?.is_some())
    }

    /// A base type's full transitive subtype set, including the base itself.
    ///
    /// `task` → `[task, issue, bug, …]`. This is the descendant closure the
    /// query engine expands a `node_type` filter into, so a query for a base
    /// type matches every schema extending it (ADR-078).
    ///
    /// Walks `out_node → in_node`, since a declaration stores `in_node` as the
    /// declaring (child) schema. Inverting this silently returns ancestors
    /// instead of descendants.
    ///
    /// The recursive step is a **correlated subquery, not a join** — the same
    /// constraint `mention_containers_query` documents at length. The join form
    /// lets SQLite drive off `idx_rel_type` and scan every edge of that type
    /// per step; the correlated form forces `idx_rel_out (out_node,
    /// relationship_type)`. Do not "simplify" it.
    pub async fn get_subtype_closure(&self, base_type: &str) -> Result<Vec<String>> {
        self.walk_extends_closure(base_type, ExtendsDirection::Descendants)
            .await
    }

    /// `_in_tx` twin of [`Self::get_subtype_closure`], for a caller already
    /// inside a write transaction (`rename_schema_field_in_tx`'s data
    /// migration, which needs `type_id`'s full descendant closure to rekey
    /// every subtype instance's property data — see `Tx`'s module doc on why
    /// only [`Tx::conn`] may be touched from inside `with_transaction`, never
    /// [`Self::read`]/[`Self::write`]). Same query, same `INDEXED BY` plan,
    /// run against the transaction's own connection instead of a pooled
    /// reader — which also makes it see the transaction's own uncommitted
    /// writes, though no `_in_tx` caller of this mutates `extends` edges
    /// mid-transaction today.
    pub(crate) async fn get_subtype_closure_in_tx(
        tx: &Tx<'_>,
        base_type: &str,
    ) -> Result<Vec<String>> {
        let sql = extends_closure_sql(ExtendsDirection::Descendants);

        let mut rows = tx
            .conn()
            .query(
                &sql,
                libsql::params![
                    base_type.to_string(),
                    crate::models::schema::EXTENDS_RELATIONSHIP
                ],
            )
            .await
            .context("Failed to walk extends closure in transaction")?;

        let mut types = Vec::new();
        while let Some(row) = rows.next().await? {
            types.push(row.get(0)?);
        }
        types.sort();
        types.dedup();
        Ok(types)
    }

    /// Shared recursive walk over `extends` edges.
    ///
    /// Only the descendant direction has a caller: ancestry is resolved
    /// in-memory from [`Self::get_extends_parent_map`] (one query for every
    /// edge, walked by `resolve_ancestor_chain`) rather than one recursive
    /// query per type, because the trigger engine needs every type's ancestry
    /// at once to build its cache. The direction parameter is kept so the
    /// endpoint swap stays named rather than inlined as bare column strings —
    /// getting it backwards silently inverts the closure.
    async fn walk_extends_closure(
        &self,
        seed: &str,
        direction: ExtendsDirection,
    ) -> Result<Vec<String>> {
        let sql = extends_closure_sql(direction);

        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![
                    seed.to_string(),
                    crate::models::schema::EXTENDS_RELATIONSHIP
                ],
            )
            .await
            .context("Failed to walk extends closure")?;

        let mut types = Vec::new();
        while let Some(row) = rows.next().await? {
            types.push(row.get(0)?);
        }

        // `UNION` (not `UNION ALL`) already terminates a cycle by discarding
        // the repeat, so a corrupt edge set yields a finite set rather than
        // looping to the depth cap.
        types.sort();
        types.dedup();
        Ok(types)
    }

    /// The targets of every `relationship_type` edge whose `flag` edge field
    /// is JSON `true`, keyed by source, in edge order. Any other value of the
    /// field, or its absence, leaves the edge out.
    pub async fn get_flagged_edge_targets(
        &self,
        relationship_type: &str,
        flag: &str,
    ) -> Result<HashMap<String, Vec<String>>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT in_node, out_node FROM relationship \
                 WHERE relationship_type = ?1 \
                   AND json_type(properties, '$.' || ?2) = 'true' \
                 ORDER BY rowid",
                libsql::params![relationship_type.to_string(), flag.to_string()],
            )
            .await
            .context("Failed to query flagged edges")?;
        let mut targets: HashMap<String, Vec<String>> = HashMap::new();
        while let Some(row) = rows.next().await? {
            let source: String = row.get(0)?;
            let target: String = row.get(1)?;
            targets.entry(source).or_default().push(target);
        }
        Ok(targets)
    }

    /// The targets of every `relationship_type` edge leaving one of
    /// `source_ids`, keyed by source, in edge order. One query for the whole
    /// set of sources (chunked under SQLite's variable limit), so a caller
    /// holding several nodes does not read their edges one node at a time. A
    /// source with no such edge has no entry.
    pub async fn get_edge_targets_by_source(
        &self,
        source_ids: &[String],
        relationship_type: &str,
    ) -> Result<HashMap<String, Vec<String>>> {
        const ID_CHUNK: usize = 900;
        let mut targets: HashMap<String, Vec<String>> = HashMap::new();
        for chunk in source_ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (2..chunk.len() + 2).map(|i| format!("?{i}")).collect();
            let sql = format!(
                "SELECT in_node, out_node FROM relationship \
                 WHERE relationship_type = ?1 AND in_node IN ({}) ORDER BY rowid",
                placeholders.join(", ")
            );
            let mut params = vec![libsql::Value::Text(relationship_type.to_string())];
            params.extend(chunk.iter().map(|id| libsql::Value::Text(id.clone())));
            let mut rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to query edge targets by source")?;
            while let Some(row) = rows.next().await? {
                let source: String = row.get(0)?;
                let target: String = row.get(1)?;
                targets.entry(source).or_default().push(target);
            }
        }
        Ok(targets)
    }

    /// The sources of every `relationship_type` edge arriving at one of
    /// `target_ids`, keyed by target, in edge order: the inbound counterpart
    /// of [`Self::get_edge_targets_by_source`]. A target with no such edge
    /// has no entry.
    pub async fn get_edge_sources_by_target(
        &self,
        target_ids: &[String],
        relationship_type: &str,
    ) -> Result<HashMap<String, Vec<String>>> {
        const ID_CHUNK: usize = 900;
        let mut sources: HashMap<String, Vec<String>> = HashMap::new();
        for chunk in target_ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (2..chunk.len() + 2).map(|i| format!("?{i}")).collect();
            let sql = format!(
                "SELECT out_node, in_node FROM relationship \
                 WHERE relationship_type = ?1 AND out_node IN ({}) ORDER BY rowid",
                placeholders.join(", ")
            );
            let mut params = vec![libsql::Value::Text(relationship_type.to_string())];
            params.extend(chunk.iter().map(|id| libsql::Value::Text(id.clone())));
            let mut rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to query edge sources by target")?;
            while let Some(row) = rows.next().await? {
                let target: String = row.get(0)?;
                let source: String = row.get(1)?;
                sources.entry(target).or_default().push(source);
            }
        }
        Ok(sources)
    }

    /// Every node a `relationship_type` edge arrives at, each once, in the
    /// order its first such edge was written.
    pub async fn get_edge_target_ids(&self, relationship_type: &str) -> Result<Vec<String>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT out_node FROM relationship WHERE relationship_type = ?1 \
                 GROUP BY out_node ORDER BY MIN(rowid)",
                libsql::params![relationship_type.to_string()],
            )
            .await
            .context("Failed to query the targets of a relationship type")?;
        let mut targets = Vec::new();
        while let Some(row) = rows.next().await? {
            targets.push(row.get(0)?);
        }
        Ok(targets)
    }

    /// How many edges join `a` and `b`, in either direction and under any
    /// relationship name.
    pub async fn count_edges_between(&self, a: &str, b: &str) -> Result<i64> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT COUNT(*) FROM relationship \
                 WHERE (in_node = ?1 AND out_node = ?2) OR (in_node = ?2 AND out_node = ?1)",
                libsql::params![a.to_string(), b.to_string()],
            )
            .await
            .context("Failed to count the edges between two nodes")?;
        match rows.next().await? {
            Some(row) => Ok(row.get(0)?),
            None => Ok(0),
        }
    }

    pub async fn get_schema_declarations(
        &self,
        schema_id: &str,
    ) -> Result<Vec<SchemaRelationship>> {
        let sql = format!(
            "SELECT properties FROM relationship \
             WHERE in_node = ?1 AND {} ORDER BY rowid",
            builtin_exclusion_sql("relationship_type")
        );
        let mut rows = self
            .read()
            .await?
            .query(&sql, libsql::params![schema_id.to_string()])
            .await
            .context("Failed to query schema relationship declarations")?;

        let mut declarations = Vec::new();
        while let Some(row) = rows.next().await? {
            let props: String = row.get(0)?;
            if let Some(rel) = Self::parse_declaration_row(schema_id, &props) {
                declarations.push(rel);
            }
        }
        Ok(declarations)
    }

    /// All relationship declarations in the database, keyed by declaring schema
    /// id. One query; used to hydrate `get_all_schemas` without an N+1.
    ///
    /// The join restricts to rows whose `in_node` is a schema node — combined
    /// with the builtin-name exclusion this is the declaration invariant (see
    /// module docs on `crate::models::schema`).
    pub async fn get_all_schema_declarations(
        &self,
    ) -> Result<HashMap<String, Vec<SchemaRelationship>>> {
        let conn = self.read().await?;
        Self::schema_declarations_on(conn.connection()).await
    }

    /// [`Self::get_all_schema_declarations`] on `conn`. Reads only.
    pub(crate) async fn schema_declarations_on(
        conn: &libsql::Connection,
    ) -> Result<HashMap<String, Vec<SchemaRelationship>>> {
        let sql = format!(
            "SELECT r.in_node, r.properties FROM relationship r \
             JOIN node s ON s.id = r.in_node \
             WHERE {} AND {} ORDER BY r.rowid",
            crate::db::schema::is_exactly_sql("s.node_type", crate::models::CoreNodeType::Schema),
            builtin_exclusion_sql("r.relationship_type")
        );
        let mut rows = conn
            .query(&sql, ())
            .await
            .context("Failed to query all schema relationship declarations")?;

        let mut by_schema: HashMap<String, Vec<SchemaRelationship>> = HashMap::new();
        while let Some(row) = rows.next().await? {
            let schema_id: String = row.get(0)?;
            let props: String = row.get(1)?;
            if let Some(rel) = Self::parse_declaration_row(&schema_id, &props) {
                by_schema.entry(schema_id).or_default().push(rel);
            }
        }
        Ok(by_schema)
    }

    /// Replace the relationship declarations of `schema_id` with `relationships`,
    /// atomically, diffing by name so unchanged declarations keep their row (no
    /// delete/reinsert churn, stable edge ids, no spurious events).
    ///
    /// The NAME invariants are enforced here and in the `_in_tx` twin, at the
    /// lowest write layer, so no caller (core-schema seeding included) can
    /// bypass them: a declared name may not collide with a built-in structural
    /// relationship (the builtin exclusion in every declaration query keys on
    /// exactly this), and names must be unique within one schema (the
    /// diff-by-name and the `relationship_type` addressing both assume it).
    /// Higher-level validation with friendlier errors (target existence,
    /// live-instance-edge protection) lives in
    /// `NodeService::set_schema_relationships`.
    pub async fn set_schema_declarations(
        &self,
        schema_id: &str,
        relationships: &[SchemaRelationship],
    ) -> Result<SchemaDeclarationChanges> {
        let mut seen_names: HashSet<&str> = HashSet::new();
        for rel in relationships {
            if crate::models::schema::is_builtin_relationship(&rel.name) {
                return Err(anyhow::anyhow!(
                    "relationship name '{}' is reserved for a built-in structural relationship",
                    rel.name
                ));
            }
            if !seen_names.insert(rel.name.as_str()) {
                return Err(anyhow::anyhow!(
                    "duplicate relationship declaration name '{}' on schema '{}'",
                    rel.name,
                    schema_id
                ));
            }
            // The type system requires `reverse_name` but cannot require it to
            // be meaningful. An empty one is stored verbatim, satisfies every
            // NULL check, populates the index, and names nothing — so reject it
            // here rather than let it reach the column.
            if rel.reverse_name.trim().is_empty() {
                return Err(anyhow::anyhow!(
                    "relationship '{}' on schema '{}' must declare a non-empty reverse name",
                    rel.name,
                    schema_id
                ));
            }
        }

        let now = Utc::now().to_rfc3339();
        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin schema declaration transaction")?;

        // Existing declaration rows, keyed by declared name.
        let select_sql = format!(
            "SELECT id, out_node, relationship_type, properties FROM relationship \
             WHERE in_node = ?1 AND {}",
            builtin_exclusion_sql("relationship_type")
        );
        let mut rows = tx
            .query(&select_sql, libsql::params![schema_id.to_string()])
            .await
            .context("Failed to read existing schema declarations")?;
        let mut existing: HashMap<String, (String, String, String)> = HashMap::new();
        while let Some(row) = rows.next().await? {
            let id: String = row.get(0)?;
            let out_node: String = row.get(1)?;
            let rel_type: String = row.get(2)?;
            let props: String = row.get(3)?;
            existing.insert(rel_type, (id, out_node, props));
        }

        let mut changes = SchemaDeclarationChanges::default();

        // Upsert the new set.
        for rel in relationships {
            let out_node = declaration_out_node(schema_id, rel).to_string();
            let props_json = serde_json::to_string(rel)
                .context("Failed to serialize schema relationship declaration")?;

            match existing.remove(&rel.name) {
                Some((_, ref old_out, ref old_props))
                    if *old_out == out_node && *old_props == props_json =>
                {
                    // Unchanged — keep the row as-is.
                }
                Some((id, _, _)) => {
                    tx.execute(
                        "UPDATE relationship SET out_node = ?1, properties = ?2, \
                         reverse_relationship_type = ?3, \
                         version = version + 1, modified_at = ?4 WHERE id = ?5",
                        libsql::params![
                            out_node.clone(),
                            props_json,
                            rel.reverse_name.clone(),
                            now.clone(),
                            id.clone()
                        ],
                    )
                    .await
                    .context("Failed to update schema declaration edge")?;
                    changes.updated.push((id, out_node, rel.clone()));
                }
                None => {
                    let rel_id = uuid::Uuid::new_v4().to_string();
                    tx.execute(
                        "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8)",
                        libsql::params![
                            rel_id.clone(),
                            schema_id.to_string(),
                            out_node.clone(),
                            rel.name.clone(),
                            rel.reverse_name.clone(),
                            props_json,
                            now.clone(),
                            now.clone()
                        ],
                    )
                    .await
                    .context("Failed to insert schema declaration edge")?;
                    changes.created.push((rel_id, out_node, rel.clone()));
                }
            }
        }

        // Whatever remains in `existing` is no longer declared — delete.
        for (name, (id, out_node, _)) in existing {
            tx.execute(
                "DELETE FROM relationship WHERE id = ?1",
                libsql::params![id.clone()],
            )
            .await
            .context("Failed to delete schema declaration edge")?;
            changes.deleted.push((id, out_node, name));
        }

        tx.commit()
            .await
            .context("Failed to commit schema declaration transaction")?;
        Ok(changes)
    }

    /// `_in_tx` twin of [`Self::set_schema_declarations`] (ADR-069 §1a/S3).
    /// Identical upsert/delete logic, run against the caller's `tx` instead
    /// of opening its own — this is what lets `handle_create_schema` and
    /// `handle_update_schema` compose the relationship-declaration write
    /// into the same transaction as the schema node and description
    /// subtree writes, and core-schema seeding write the schema nodes and
    /// their declarations as one unit.
    ///
    /// Does NOT bump the schema node's `version`. Every caller must also
    /// write the schema node in the same transaction (every current caller
    /// does: create and update rewrite it, seeding creates it), because that
    /// bump is what `handle_update_schema`'s pre-write
    /// version check relies on to detect a concurrent change: a
    /// declaration-only write that skipped it would go unseen, and a
    /// concurrent `update_schema` holding a stale declaration list would
    /// silently revert it. Bumping here instead would double-bump every
    /// `update_schema` and desync the version its `NodeUpdated` event reports.
    pub(crate) async fn set_schema_declarations_in_tx(
        tx: &super::tx::Tx<'_>,
        schema_id: &str,
        relationships: &[SchemaRelationship],
    ) -> Result<SchemaDeclarationChanges> {
        let mut seen_names: HashSet<&str> = HashSet::new();
        for rel in relationships {
            if crate::models::schema::is_builtin_relationship(&rel.name) {
                return Err(anyhow::anyhow!(
                    "relationship name '{}' is reserved for a built-in structural relationship",
                    rel.name
                ));
            }
            if !seen_names.insert(rel.name.as_str()) {
                return Err(anyhow::anyhow!(
                    "duplicate relationship declaration name '{}' on schema '{}'",
                    rel.name,
                    schema_id
                ));
            }
            // The type system requires `reverse_name` but cannot require it to
            // be meaningful. An empty one is stored verbatim, satisfies every
            // NULL check, populates the index, and names nothing — so reject it
            // here rather than let it reach the column.
            if rel.reverse_name.trim().is_empty() {
                return Err(anyhow::anyhow!(
                    "relationship '{}' on schema '{}' must declare a non-empty reverse name",
                    rel.name,
                    schema_id
                ));
            }
        }

        let now = Utc::now().to_rfc3339();
        let conn = tx.conn();

        let select_sql = format!(
            "SELECT id, out_node, relationship_type, properties FROM relationship \
             WHERE in_node = ?1 AND {}",
            builtin_exclusion_sql("relationship_type")
        );
        let mut rows = conn
            .query(&select_sql, libsql::params![schema_id.to_string()])
            .await
            .context("Failed to read existing schema declarations")?;
        let mut existing: HashMap<String, (String, String, String)> = HashMap::new();
        while let Some(row) = rows.next().await? {
            let id: String = row.get(0)?;
            let out_node: String = row.get(1)?;
            let rel_type: String = row.get(2)?;
            let props: String = row.get(3)?;
            existing.insert(rel_type, (id, out_node, props));
        }

        let mut changes = SchemaDeclarationChanges::default();

        for rel in relationships {
            let out_node = declaration_out_node(schema_id, rel).to_string();
            let props_json = serde_json::to_string(rel)
                .context("Failed to serialize schema relationship declaration")?;

            match existing.remove(&rel.name) {
                Some((_, ref old_out, ref old_props))
                    if *old_out == out_node && *old_props == props_json =>
                {
                    // Unchanged — keep the row as-is.
                }
                Some((id, _, _)) => {
                    conn.execute(
                        "UPDATE relationship SET out_node = ?1, properties = ?2, \
                         reverse_relationship_type = ?3, \
                         version = version + 1, modified_at = ?4 WHERE id = ?5",
                        libsql::params![
                            out_node.clone(),
                            props_json,
                            rel.reverse_name.clone(),
                            now.clone(),
                            id.clone()
                        ],
                    )
                    .await
                    .context("Failed to update schema declaration edge")?;
                    changes.updated.push((id, out_node, rel.clone()));
                }
                None => {
                    let rel_id = uuid::Uuid::new_v4().to_string();
                    conn.execute(
                        "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8)",
                        libsql::params![
                            rel_id.clone(),
                            schema_id.to_string(),
                            out_node.clone(),
                            rel.name.clone(),
                            rel.reverse_name.clone(),
                            props_json,
                            now.clone(),
                            now.clone()
                        ],
                    )
                    .await
                    .context("Failed to insert schema declaration edge")?;
                    changes.created.push((rel_id, out_node, rel.clone()));
                }
            }
        }

        for (name, (id, out_node, _)) in existing {
            conn.execute(
                "DELETE FROM relationship WHERE id = ?1",
                libsql::params![id.clone()],
            )
            .await
            .context("Failed to delete schema declaration edge")?;
            changes.deleted.push((id, out_node, name));
        }

        Ok(changes)
    }

    /// Count the INSTANCE-level edges named `relationship_name` whose source
    /// node is of one of `source_types`: the types whose edges under that name
    /// a declaration owns, which the caller resolves through the `extends`
    /// chain. A schema node has `node_type = 'schema'`, never one of them, so
    /// declaration edges never match — this is the shared scoping rule
    /// (endpoint type, not name) that keeps declarations and instance edges
    /// apart in the one table.
    pub async fn count_instance_edges_from_types(
        &self,
        relationship_name: &str,
        source_types: &[String],
    ) -> Result<i64> {
        if source_types.is_empty() {
            return Ok(0);
        }
        let placeholders: Vec<String> = (2..source_types.len() + 2)
            .map(|i| format!("?{i}"))
            .collect();
        let sql = format!(
            "SELECT COUNT(*) FROM relationship r \
             JOIN node s ON s.id = r.in_node \
             WHERE r.relationship_type = ?1 AND s.node_type IN ({})",
            placeholders.join(", ")
        );
        let mut params = vec![libsql::Value::Text(relationship_name.to_string())];
        params.extend(source_types.iter().map(|t| libsql::Value::Text(t.clone())));
        let mut rows = self
            .read()
            .await?
            .query(&sql, params)
            .await
            .context("Failed to count instance edges for declaration")?;
        let row = rows
            .next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("No count result"))?;
        Ok(row.get::<i64>(0).unwrap_or(0))
    }

    /// Refuse to delete a core schema, or a schema node that still has
    /// relationship declarations pointing at or from it — including an
    /// `extends` from a live child, which would otherwise silently lose every
    /// inherited field and relationship (ADR-078). `relationship.in_node`/
    /// `out_node` carry `ON DELETE CASCADE`, so an unguarded delete would
    /// silently destroy the declarations (and strand any instance edges written
    /// under them). A non-schema node passes without a query.
    pub(super) async fn assert_schema_deletable(&self, node: &Node) -> Result<()> {
        if !crate::models::CoreNodeType::Schema.is_exactly(&node.node_type) {
            return Ok(());
        }
        if crate::models::schema_node::is_core_schema(node) {
            return Err(anyhow::anyhow!(
                "schema_is_core: schema '{}' is a core type and cannot be deleted",
                node.id
            ));
        }
        let count = self.count_schema_declaration_edges(&node.id).await?;
        if count > 0 {
            return Err(anyhow::anyhow!(
                "schema_has_declarations: schema '{}' has {} relationship declaration(s) \
                 pointing at or from it; remove them via update_schema before deleting the schema",
                node.id,
                count
            ));
        }
        Ok(())
    }

    /// Count declaration edges touching `schema_id` on either end (declared BY
    /// it or targeting it). Used to block deleting a schema node out from under
    /// its declarations — `relationship.in_node`/`out_node` carry `ON DELETE
    /// CASCADE`, so an unguarded node delete would silently destroy them.
    ///
    /// `extends` is deliberately asymmetric here, unlike every other
    /// declaration type: a row where `schema_id` is the declaring (child)
    /// side (`in_node`) is excluded from the count, because deleting the
    /// schema deletes that row right along with it — nothing else refers to
    /// *this* schema's own `extends` declaration once this schema is gone.
    /// A row where `schema_id` is the target (parent, `out_node`) side still
    /// counts: some other, still-live schema extends it, and cascading that
    /// row away would silently strand that child with no parent, exactly the
    /// kind of silent corruption this guard exists to prevent. Without this
    /// asymmetry, any schema ever given a parent via `extends` would become
    /// permanently undeletable — `update_schema`'s dedicated `extends`
    /// parameter re-targets the edge but, unlike `remove_relationships`
    /// (which is rejected for `extends`/`extended_by`, see
    /// `reject_reserved_relationship_removal_names`), never clears it, so a
    /// schema's own declaration could otherwise never be cleared any other
    /// way than deleting the schema itself.
    pub async fn count_schema_declaration_edges(&self, schema_id: &str) -> Result<i64> {
        let sql = format!(
            "SELECT COUNT(*) FROM relationship r \
             JOIN node a ON a.id = r.in_node \
             JOIN node b ON b.id = r.out_node \
             WHERE (r.in_node = ?1 OR r.out_node = ?1) \
               AND {} AND {} \
               AND {} \
               AND NOT (r.relationship_type = '{}' AND r.in_node = ?1)",
            crate::db::schema::is_exactly_sql("a.node_type", crate::models::CoreNodeType::Schema),
            crate::db::schema::is_exactly_sql("b.node_type", crate::models::CoreNodeType::Schema),
            builtin_exclusion_sql("r.relationship_type"),
            EXTENDS_RELATIONSHIP
        );
        let mut rows = self
            .read()
            .await?
            .query(&sql, libsql::params![schema_id.to_string()])
            .await
            .context("Failed to count schema declaration edges")?;
        let row = rows
            .next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("No count result"))?;
        Ok(row.get::<i64>(0).unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The shared root-only rule: a parented member is rejected unless it is a
    /// `person`, with no collection exemption — the rule both guard twins run.
    #[test]
    fn root_only_member_rule_exempts_only_person() {
        assert!(check_root_only_member("a".into(), "text".into(), 0, 0).is_ok());
        assert!(check_root_only_member("b".into(), "person".into(), 1, 1).is_ok());
        for node_type in ["text", "task", "collection"] {
            let err = check_root_only_member("c".into(), node_type.into(), 1, 0).unwrap_err();
            let violation = err
                .downcast_ref::<super::super::TreeInvariantViolation>()
                .expect("a typed TreeInvariantViolation");
            assert_eq!(
                violation.rule,
                super::super::TreeInvariantRule::MemberOfNotRoot
            );
            assert_eq!(violation.node_id.as_deref(), Some("c"));
        }
    }

    #[test]
    fn root_only_membership_chunks_dedup_and_split() {
        let ids: Vec<String> = (0..ROOT_ONLY_ID_CHUNK + 1)
            .map(|i| format!("n{i}"))
            .collect();
        let mut refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        refs.push("n0");
        let chunks = root_only_membership_chunks(&refs);
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            chunks.iter().map(Vec::len).sum::<usize>(),
            ROOT_ONLY_ID_CHUNK + 1
        );
        assert!(root_only_membership_chunks(&[]).is_empty());
    }

    #[test]
    fn root_only_membership_query_numbers_placeholders_per_chunk() {
        let (sql, params) = root_only_membership_query(&["a", "b"]);
        assert!(sql.ends_with("IN (?1, ?2)"));
        assert_eq!(params.len(), 2);
    }

    /// Query-plan regression check for `get_incoming_mention_containers`'s
    /// recursive CTE. The recursive step must resolve via the correlated
    /// subquery form (`out_node = ? AND relationship_type = 'has_child'`
    /// inside a `SELECT`), which SQLite drives through `idx_rel_out
    /// (out_node, relationship_type)`. A `JOIN ... WHERE r.relationship_type
    /// = 'has_child'` form instead lets SQLite pick `idx_rel_type` as the
    /// driving index and scan every `has_child` edge per recursive step —
    /// measured as the difference between an 8ms and a 393ms query on a
    /// database with ~31k `has_child` edges. This test locks the query
    /// shape actually used by `get_incoming_mention_containers` so that
    /// regression can't silently return.
    #[tokio::test]
    async fn container_resolution_query_does_not_scan_idx_rel_type() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = SqliteStore::new(db_path).await?;

        // Binds the exact same query text `get_incoming_mention_containers`
        // runs (see `mention_containers_query`'s doc comment) — this can't
        // silently drift out of sync with the production query.
        let mut rows = store
            .read()
            .await?
            .query(
                &format!("EXPLAIN QUERY PLAN {}", mention_containers_query()),
                libsql::params!["x".to_string()],
            )
            .await
            .context("Failed to run EXPLAIN QUERY PLAN")?;

        let mut detail = String::new();
        while let Some(row) = rows.next().await? {
            let d: String = row.get(3)?; // EXPLAIN QUERY PLAN: (id, parent, notused, detail)
            detail.push_str(&d);
            detail.push(' ');
        }

        assert!(
            !detail.contains("idx_rel_type"),
            "container-resolution query must not use idx_rel_type (full has_child scan); plan was: {detail}"
        );
        Ok(())
    }

    /// Every [`ExtendsDirection`] there is, so the plan test below covers each
    /// direction rather than only the one that happens to have a caller.
    ///
    /// This list is not itself compiler-enforced — nothing rejects a variant
    /// missing from it. What forces the issue is the exhaustive `match` in
    /// [`ExtendsDirection::columns`]: a new variant fails to compile there, and
    /// whoever fixes that has to pick an index name, which is the moment to add
    /// it here too. Treat this as the checklist that lands you in the right
    /// file, not as the guard itself.
    const ALL_EXTENDS_DIRECTIONS: &[ExtendsDirection] = &[ExtendsDirection::Descendants];

    /// The closure walk must drive off the endpoint composite
    /// (`idx_rel_out (out_node, relationship_type)` for descendants), not
    /// `idx_rel_type (relationship_type)` — for **every** direction.
    ///
    /// Mirrors `container_resolution_query_does_not_scan_idx_rel_type` for the
    /// `extends` closure. The distinction matters for the same reason it does
    /// there: driving off `relationship_type` scans every edge of that type
    /// per recursive step. `extends` selects a far smaller partition than
    /// `has_child`, so the absolute cost is low today — but this pins the
    /// claim the doc comment makes, so a future edit that changes the plan
    /// fails here rather than silently regressing.
    ///
    /// Iterating the directions rather than hard-coding the descendant one is
    /// what makes this test an actual guard on the direction → index mapping.
    /// `INDEXED BY` naming a *wrong but existing* index is not an error — it
    /// pins a bad plan silently, and the only symptom is a slow query. A
    /// direction added with a mismatched index fails here instead.
    #[tokio::test]
    async fn extends_closure_query_drives_off_the_endpoint_index() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = SqliteStore::new(db_path).await?;

        for &direction in ALL_EXTENDS_DIRECTIONS {
            let cols = direction.columns();

            // The pinned index must be the composite led by the column the
            // recursive step matches on. Checked before the plan, because a
            // mismatch here is the failure the plan assertion cannot see: an
            // index that exists but leads with the wrong column still parses,
            // still runs, and still returns correct rows.
            assert_eq!(
                cols.index,
                format!("idx_rel_{}", cols.step_from.trim_end_matches("_node")),
                "{direction:?} pins {} but matches on {} — INDEXED BY against a \
                 wrong-but-existing index does not error, it silently pins a bad plan",
                cols.index,
                cols.step_from
            );

            // The exact text `walk_extends_closure` runs, built by the same
            // function.
            let sql = extends_closure_sql(direction);

            let mut rows = store
                .read()
                .await?
                .query(
                    &format!("EXPLAIN QUERY PLAN {sql}"),
                    libsql::params!["task".to_string(), "extends".to_string()],
                )
                .await
                .context("Failed to run EXPLAIN QUERY PLAN")?;

            let mut detail = String::new();
            while let Some(row) = rows.next().await? {
                let d: String = row.get(3)?;
                detail.push_str(&d);
                detail.push(' ');
            }

            assert!(
                detail.contains(cols.index),
                "the {direction:?} closure step should use {} ({}, relationship_type); \
                 plan was: {detail}",
                cols.index,
                cols.step_from
            );
            assert!(
                !detail.contains("idx_rel_type"),
                "the {direction:?} closure step must not drive off idx_rel_type, which \
                 scans every edge of that type per recursive step; plan was: {detail}"
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn collection_members_recursive_query_drives_off_idx_rel_out() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;

        for include_archived in [false, true] {
            let sql = collection_members_recursive_sql(include_archived);
            let mut rows = store
                .read()
                .await?
                .query(
                    &format!("EXPLAIN QUERY PLAN {sql}"),
                    libsql::params!["col-1".to_string()],
                )
                .await
                .context("Failed to run EXPLAIN QUERY PLAN")?;
            let mut detail = String::new();
            while let Some(row) = rows.next().await? {
                let d: String = row.get(3)?;
                detail.push_str(&d);
                detail.push(' ');
            }
            assert!(
                detail.contains("idx_rel_out"),
                "collection_members_recursive_sql(include_archived={include_archived}) must probe idx_rel_out; plan was: {detail}"
            );
            assert!(
                !detail.contains("idx_rel_type") && !detail.contains("idx_node_lifecycle"),
                "collection_members_recursive_sql(include_archived={include_archived}) must not scan idx_rel_type or idx_node_lifecycle; plan was: {detail}"
            );
        }
        Ok(())
    }
}
