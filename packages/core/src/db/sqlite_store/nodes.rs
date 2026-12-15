//! `SqliteStore` methods — nodes concern (split from the god-object per ADR-053 prep).
use super::*;

/// One row of a bulk hierarchy insert: `(id, node_type, content, parent_id,
/// order, properties, title)`. The title is derived by the caller with
/// `NodeService::derive_title` — the store applies no title rule of its own,
/// so bulk and single-node creation cannot disagree.
pub type BulkNodeRow = (
    String,
    String,
    String,
    Option<String>,
    f64,
    serde_json::Value,
    Option<String>,
);

/// What a listing in the `Knowledge` search scope leaves out. See
/// [`SqliteStore::list_knowledge_nodes`].
///
/// Every such listing leaves out a fragment of a system root: a node whose
/// own type the scope returns, sitting under a root whose type it does not.
/// The paragraphs of a skill are `text` nodes, but they are the skill's body
/// and not the user's own. A node whose own type is outside the scope is not
/// judged by its root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnowledgeListing {
    /// Also leave out every node whose own type the scope does not return.
    /// Off for a listing that names its types, which gets those types.
    pub scope_types_only: bool,
}

/// The core types the `Knowledge` search scope does not return. A
/// user-defined type is never one of them, whatever it extends.
fn system_types() -> Vec<crate::models::CoreNodeType> {
    crate::models::CoreNodeType::ALL
        .into_iter()
        .filter(|t| !crate::services::embedding_service::KNOWLEDGE_CORE_TYPES.contains(t))
        .collect()
}

/// The conditions of a [`KnowledgeListing`] on the `node` row `row` (the
/// table's name or its alias).
///
/// The type check is the SQL form of
/// [`crate::services::NodeEmbeddingService::matches_scope`] for the
/// `Knowledge` scope and must stay in step with it: one of the scope's core
/// types or a user-defined type (the id of a schema that is not built in),
/// and not a built-in schema.
///
/// The fragment check walks `has_child` up from the row to its root. Each
/// step is a correlated subquery on the node it leaves, which the
/// `(out_node, relationship_type)` index serves; a `JOIN` would let SQLite
/// drive the walk from `idx_rel_type` and scan every `has_child` edge per
/// step. The arms are joined with `UNION`, so a cycle ends the walk.
fn knowledge_listing_conditions(row: &str, listing: KnowledgeListing) -> Vec<String> {
    use crate::db::schema::{is_core_schema_sql, is_exactly_one_of_sql};

    let own_type = format!("{row}.node_type");
    let system = system_types();
    let parent_edge =
        "FROM relationship r WHERE r.out_node = up.nid AND r.relationship_type = 'has_child'";
    let mut conditions = Vec::new();

    if listing.scope_types_only {
        conditions.push(format!(
            "({knowledge} OR {own_type} IN (SELECT s.id FROM node s WHERE {user_schema})) \
             AND NOT {core_schema}",
            knowledge = is_exactly_one_of_sql(
                &own_type,
                crate::services::embedding_service::KNOWLEDGE_CORE_TYPES
            ),
            user_schema = format_args!(
                "{} AND NOT {}",
                crate::db::schema::is_exactly_sql(
                    "s.node_type",
                    crate::models::CoreNodeType::Schema
                ),
                is_core_schema_sql("s")
            ),
            core_schema = is_core_schema_sql(row),
        ));
    }

    conditions.push(format!(
        "({own_is_system} OR NOT EXISTS (\
            WITH RECURSIVE up(nid) AS (\
                SELECT {row}.id \
                UNION \
                SELECT (SELECT r.in_node {parent_edge}) FROM up \
                 WHERE EXISTS (SELECT 1 {parent_edge})\
            ) \
            SELECT 1 FROM up \
             WHERE up.nid <> {row}.id \
               AND NOT EXISTS (SELECT 1 {parent_edge}) \
               AND {root_is_system}))",
        own_is_system = is_exactly_one_of_sql(&own_type, &system),
        root_is_system = is_exactly_one_of_sql(
            "(SELECT t.node_type FROM node t WHERE t.id = up.nid)",
            &system
        ),
    ));

    conditions
}

/// Token cap on an entity-resolution query. Matches `BM25_MAX_TOKENS`'s intent
/// — bound a long message to a fixed query cost — but is its own constant
/// because the two searches answer different questions.
///
/// Measured to support: up to six name tokens in one message, kept whole —
/// three two-token names ("Link Northwind Trading and Contoso Ltd to the
/// Riverside Hall event"), or a three-token name plus a two-token one. Pinned
/// by `entity_token_selection_tests`.
///
/// Past that the cap is the accepted limit: each name, in message order, is
/// kept whole if it still fits and skipped otherwise — so a later short name
/// can win over an earlier long one — leftover budget goes to a partial of the
/// first skipped name, and a name beyond that is not searched at all ("Link
/// Northwind Trading, Contoso Ltd, Fabrikam Inc and Riverside Hall" never
/// searches Riverside Hall). That name is absent from the resolution rather than reported as
/// nonexistent: the other names still resolve, so the tier is `Resolved`, not
/// the `NoMatch` that renders as "does not exist". Four-name messages were
/// judged rare enough not to justify a larger query.
///
/// WHICH tokens the cap keeps matters more than the number — see
/// `select_entity_tokens`. Raising this alone moves the cliff rather than
/// removing it: with front-first or per-token selection, a longer budget is
/// spent the same way, just further along.
const ENTITY_RESOLUTION_MAX_TOKENS: usize = 6;

/// Words a request uses to name a KIND of record rather than one record.
///
/// "Create a new task called …" shares "task" with every title that mentions
/// one, and with nothing the user named. A type word is the neighbourhood of a
/// kind, not a mention, so a title that shares only type words with the
/// message is not listed, unless the title is made of nothing else. "turn off
/// the rollover play" still resolves its play by "rollover".
///
/// Covers the built-in record types a request names, as the Stage-1 type line
/// does; a user-defined type's name is not covered.
fn is_record_type_word(token: &str) -> bool {
    const TYPE_WORDS: &[&str] = &[
        "task",
        "project",
        "spec",
        "decision",
        "person",
        "people",
        "collection",
        "query",
        "play",
        "text",
    ];
    let token = token.to_lowercase();
    let singular = token
        .strip_suffix("ies")
        .map(|stem| format!("{stem}y"))
        .or_else(|| token.strip_suffix('s').map(str::to_string))
        .unwrap_or_else(|| token.clone());
    TYPE_WORDS.contains(&token.as_str()) || TYPE_WORDS.contains(&singular.as_str())
}

/// Choose which of `message`'s tokens an entity-resolution query searches for,
/// lowercased and in message order.
///
/// Same tokenization as `bm25_search_titles`, and deliberately the same
/// stop-word list: the words that make a search query noisy ("the", "what",
/// "how") make an entity lookup noisy for the same reason.
///
/// Which tokens the cap KEEPS is the part that matters. Taking the first N is
/// wrong: the budget is spent on whatever the sentence opens with, and a name
/// late in the message never reaches the index — the tier reports no match,
/// which renders as a positive claim that the named thing does not exist.
///
/// So the budget is spent in three tiers:
///
/// 1. **Names, whole.** A name is a run of adjacent capitalised words, ended
///    by a lowercase word, a stop word, or trailing punctuation ("Northwind
///    Trading, Contoso Ltd" is two names). Runs are taken in message order,
///    each only if it fits entirely; a run that does not fit is skipped, not
///    truncated, so a later shorter name can still be kept whole. Keeping a
///    run as a unit is what stops one name's second token competing
///    individually against the next name's first.
/// 2. **Sentence-initial capitals.** A capital at the start of a sentence is
///    grammar, not evidence of a name — without this rule "Link" joins
///    "Link Northwind Trading" into a three-token run, and in a three-entity
///    message that is the token that pushes the last name out. Demoted, not
///    dropped: a message that OPENS with a name still gets that word back
///    here, since it is first in message order.
/// 3. **Everything else**, in message order — so a message with no capitals
///    still falls back to the plain order, and a lowercase name is
///    deprioritised rather than dropped outright.
///
/// Leftover budget after tier 1 goes first to the unkept tokens of names that
/// did not fit, in message order — a partial name can still reach its node,
/// since the query ORs its tokens.
///
/// "Prefer the longest run" was measured and rejected twice: on Title Case
/// input the whole sentence is one run, and on a multi-entity message the
/// runs are the same length and the longest is the one a sentence-opening
/// verb has attached itself to.
///
/// RESIDUAL: a Title Case register makes filler look like names. Whole-run
/// packing rescues "Could You Kindly Update The Customer Record And Billing
/// Address For Northwind Trading" — the five-token filler run cannot fit, so
/// it is skipped and the name after it kept whole — but only because that
/// run is long. Filler split into short runs by stop words competes equally
/// with the real name, first come first served: "Could You Update The
/// Customer Record For The Billing Team At Northwind Trading" keeps only
/// `northwind` of the name.
///
/// Over budget, a name that OPENS the message can be searched by its second
/// word alone, since its demoted first word is refilled after the skipped
/// names' tokens: "Northwind Trading asked about Contoso Ltd, Fabrikam Inc
/// and Riverside Hall" searches `trading`, not `northwind`. Refilling a
/// demoted word that directly precedes a run first would fix this but trade
/// it for the opposite error — "Link" before "Acme Holdings International"
/// would then take the slot a skipped name's token should get.
fn select_entity_tokens(message: &str) -> Vec<String> {
    struct Token<'a> {
        text: &'a str,
        pos: usize,
        capitalised: bool,
        sentence_initial: bool,
        /// The word carried trailing punctuation, so no name continues past it.
        ends_run: bool,
    }

    let mut tokens: Vec<Token> = Vec::new();
    let mut at_sentence_start = true;
    for (pos, raw) in message.split_whitespace().enumerate() {
        let sentence_initial = at_sentence_start;
        at_sentence_start = raw.ends_with(['.', '!', '?']);
        let text = raw.trim_matches(|c: char| !c.is_alphanumeric());
        if text.is_empty() || BM25_STOP_WORDS.contains(&text.to_lowercase().as_str()) {
            continue;
        }
        tokens.push(Token {
            text,
            pos,
            capitalised: text.chars().next().is_some_and(char::is_uppercase),
            sentence_initial,
            ends_run: raw.ends_with(|c: char| !c.is_alphanumeric()),
        });
    }

    let mut runs: Vec<Vec<usize>> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if !t.capitalised || t.sentence_initial {
            continue;
        }
        let continues = i > 0 && {
            let prev = &tokens[i - 1];
            prev.pos + 1 == t.pos && prev.capitalised && !prev.sentence_initial && !prev.ends_run
        };
        match runs.last_mut() {
            Some(run) if continues => run.push(i),
            _ => runs.push(vec![i]),
        }
    }

    let mut keep = vec![false; tokens.len()];
    let mut budget = ENTITY_RESOLUTION_MAX_TOKENS;
    for run in &runs {
        if run.len() <= budget {
            run.iter().for_each(|&i| keep[i] = true);
            budget -= run.len();
        }
    }

    let fill = runs
        .iter()
        .flatten()
        .copied()
        .chain((0..tokens.len()).filter(|&i| tokens[i].capitalised && tokens[i].sentence_initial))
        .chain((0..tokens.len()).filter(|&i| !tokens[i].capitalised));
    for i in fill {
        if budget == 0 {
            break;
        }
        if !keep[i] {
            keep[i] = true;
            budget -= 1;
        }
    }

    tokens
        .iter()
        .zip(keep)
        .filter(|(_, kept)| *kept)
        .map(|(t, _)| t.text.to_lowercase())
        .collect()
}

/// One node whose `title` matched an entity-resolution query.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEntity {
    pub id: String,
    /// The matched title. Non-empty by construction: `node_title_fts` indexes
    /// only rows where `nullif(title, '') IS NOT NULL`.
    pub title: String,
    pub node_type: String,
    /// FTS5 bm25 score. NEGATIVE, and more negative is a better match — the
    /// sign is FTS5's, preserved so this agrees with `ORDER BY rank`.
    pub score: f64,
}

/// Where a `has_child` write placed its edge.
///
/// `respread` lists every *other* child of the same parent whose order key a
/// re-spread rewrote along the way (see `respread_children`), with its new key.
/// It is empty unless the parent's order gap collapsed. A caller that
/// announces the edge write must announce these too: a client that tracks
/// sibling order from events would otherwise compare the edge's new key
/// against the siblings' stale ones.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildPlacement {
    pub order: f64,
    pub respread: Vec<(String, f64)>,
}

/// Which times [`SqliteStore::create_node_in_tx`] gives the row it inserts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreateTimes {
    /// The current time, as both `created_at` and `modified_at`.
    Now,
    /// The node's own `created_at` and `modified_at`
    /// (`WriteContext::keep_given_times`).
    AsGiven,
}

/// What [`SqliteStore::move_node_in_tx`] did: where the node landed, and the
/// parent it had before the move (`None` if it was a root), read inside the
/// same transaction as the edge write.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NodeMove {
    pub(crate) former_parent: Option<String>,
    pub(crate) placement: ChildPlacement,
}

/// Finds `?2` among the `has_child` descendants of `?1`. Shared by
/// `validate_no_cycle` and its `_in_tx` twin. Uncapped and cycle-safe:
/// `UNION` over node ids walks each node once, so the search reaches any
/// depth and ends even over an existing loop. `CROSS JOIN` keeps the walked
/// frontier outside so each step probes an index led by `in_node` instead of
/// scanning `idx_rel_type`.
const HAS_CHILD_CYCLE_SQL: &str = r#"WITH RECURSIVE desc(node_id) AS (
    SELECT out_node FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child'
    UNION
    SELECT r.out_node FROM desc d
    CROSS JOIN relationship r
      ON r.in_node = d.node_id AND r.relationship_type = 'has_child'
)
SELECT node_id FROM desc WHERE node_id = ?2 LIMIT 1"#;

/// Every `has_child` descendant of `?1`, each once, never `?1` itself.
/// Shared by `collect_subtree_ids` and `delete_subtree_atomic`'s walk inside
/// its transaction, so the two compare the same set. `UNION`, not
/// `UNION ALL`: a node already reached is not walked again, so the walk ends
/// even on a `has_child` cycle, which matters most where it runs under the
/// write guard. `CROSS JOIN` keeps the frontier outside so each step probes
/// an index led by `in_node` instead of scanning `idx_rel_type`.
const SUBTREE_DESCENDANTS_SQL: &str = r#"WITH RECURSIVE subtree(node_id) AS (
    SELECT out_node FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child'
    UNION
    SELECT r.out_node FROM subtree s
    CROSS JOIN relationship r
      ON r.in_node = s.node_id AND r.relationship_type = 'has_child'
)
SELECT node_id FROM subtree WHERE node_id != ?1"#;

/// Every `has_child` descendant of each root id in the JSON array `?1`, up to
/// `?2` levels below its root (a root's children are level 1). `CROSS JOIN`
/// keeps the seed and recursive frontier outside so every step probes
/// `idx_rel_unique` / `idx_rel_in` by `in_node` instead of letting SQLite
/// drive off `idx_rel_type` and scan every `has_child` edge in the database
/// per depth level.
const SUBTREE_DESCENDANTS_TO_DEPTH_SQL: &str = r#"WITH RECURSIVE subtree(node_id, depth) AS (
    SELECT r.out_node, 1
    FROM json_each(?1) roots
    CROSS JOIN relationship r
      ON r.in_node = roots.value AND r.relationship_type = 'has_child'
    WHERE ?2 > 0
    UNION ALL
    SELECT r.out_node, s.depth + 1
    FROM subtree s
    CROSS JOIN relationship r
      ON r.in_node = s.node_id AND r.relationship_type = 'has_child'
    WHERE s.depth < ?2
)
SELECT DISTINCT node_id FROM subtree"#;

/// Finds `?2` among the `member_of` descendants of `?1` (up to depth 100).
/// Shared by `validate_no_member_of_cycle`, its `_in_tx` twin, and
/// `bulk_edge_would_cycle`. `CROSS JOIN` keeps the frontier outside so each
/// step probes `idx_rel_out` instead of scanning `idx_rel_type`.
pub(super) const MEMBER_OF_CYCLE_SQL: &str = r#"WITH RECURSIVE descendants(node_id, depth) AS (
    SELECT in_node, 1 FROM relationship
      WHERE out_node = ?1 AND relationship_type = 'member_of'
    UNION ALL
    SELECT r.in_node, d.depth + 1 FROM descendants d
    CROSS JOIN relationship r
      ON r.out_node = d.node_id AND r.relationship_type = 'member_of'
    WHERE d.depth < 100
)
SELECT node_id FROM descendants WHERE node_id = ?2 LIMIT 1"#;

/// The comments on any node of the JSON id array `?1` and the replies to
/// those comments, with the replies to any comment of `?1`, leaving out the
/// ids of `?1` themselves.
///
/// A delete removes these with the nodes they hang off, so a comment never
/// outlives the node it is on, and a reply never outlives its comment. A
/// comment has no children, so a delete of a single node takes its comments
/// and their replies but never its own children. `UNION` walks each row
/// once. The walk keeps each row's own lookup on the edge indexes: `CROSS
/// JOIN` puts the walked row outside, so the relationship row is found by its
/// node and type.
///
/// Only a source that is a comment is taken, so an edge named `comment_on` or
/// `reply_to` from any other node never pulls that node into a delete.
fn comment_threads_sql() -> String {
    format!(
        r#"WITH RECURSIVE doomed(node_id) AS (
    SELECT value FROM json_each(?1)
    UNION
    SELECT r.in_node FROM doomed d CROSS JOIN relationship r
        ON r.out_node = d.node_id AND r.relationship_type IN ('{comment_on}', '{reply_to}')
        JOIN node c ON c.id = r.in_node
        WHERE {is_comment}
)
SELECT DISTINCT node_id FROM doomed
WHERE node_id NOT IN (SELECT value FROM json_each(?1))
ORDER BY node_id"#,
        comment_on = crate::models::COMMENT_ON,
        reply_to = crate::models::REPLY_TO,
        is_comment =
            crate::db::schema::is_a_sql("c.node_type", &[crate::models::CoreNodeType::Comment]),
    )
}

/// The comments on `?1` and on each of its `has_child` descendants, each
/// row the comment's node columns followed by the id of the node it is on,
/// that node's outline path and the comment's `comment_on` edge fields.
///
/// The outline path is carried down the walk: a JSON array holding, for
/// each step from `?1` down to the node, the child's sibling order on its
/// `has_child` edge and its id, so comparing two paths step by step puts a
/// node after its ancestors and among its siblings in their stored order,
/// as the outline shows it. `?1` itself has the empty path. A node already
/// on the path is not walked again, so the walk ends even over a
/// `has_child` cycle.
///
/// The walk takes no path through a comment: a comment is a root with no
/// children, so no `has_child` edge leads to or from it, and its replies,
/// linked to it by `reply_to`, are never reached as part of the subtree. `CROSS JOIN` keeps the walked row outside, so each step
/// finds a node's children through an index led by `in_node` and the
/// comments on a node through `idx_rel_out`, never by scanning every edge of
/// a type.
fn comments_under_sql() -> String {
    format!(
        r#"WITH RECURSIVE subtree(node_id, path) AS (
    SELECT ?1, json('[]')
    UNION ALL
    SELECT r.out_node,
           json_insert(s.path, '$[#]',
               json_array(json_extract(r.properties, '$.order'), r.out_node))
    FROM subtree s CROSS JOIN relationship r
        ON r.in_node = s.node_id AND r.relationship_type = 'has_child'
    WHERE r.out_node != ?1 AND instr(s.path, json_quote(r.out_node)) = 0
)
SELECT n.*, r.out_node AS comment_target_id, s.path AS comment_target_path,
       r.properties AS comment_on_properties
FROM subtree s CROSS JOIN relationship r
    ON r.out_node = s.node_id AND r.relationship_type = '{comment_on}'
JOIN node n ON n.id = r.in_node
WHERE {is_comment}"#,
        comment_on = crate::models::COMMENT_ON,
        is_comment =
            crate::db::schema::is_a_sql("n.node_type", &[crate::models::CoreNodeType::Comment]),
    )
}

/// The replies to each comment id in the JSON array `?1`, through `reply_to`
/// edges named by `?2`, each row the reply's node columns followed by the id
/// of the comment it replies to, oldest first and then by id. `CROSS JOIN`
/// keeps the id list outside, so each comment's replies are found through
/// `idx_rel_out`, never by scanning every edge of a type.
fn replies_to_sql() -> String {
    format!(
        "SELECT n.*, r.out_node AS replied_comment_id \
         FROM json_each(?1) c CROSS JOIN relationship r \
             ON r.out_node = c.value AND r.relationship_type = ?2 \
         JOIN node n ON n.id = r.in_node \
         WHERE {} \
         ORDER BY n.created_at, n.id",
        crate::db::schema::is_a_sql("n.node_type", &[crate::models::CoreNodeType::Comment])
    )
}

/// One step of a node's outline path: the sibling order its `has_child`
/// edge stores, absent when it stores none, and the node's id.
type OutlineStep = (Option<f64>, String);

/// How outline path `a` compares with `b`, step by step: by sibling order,
/// an absent order before any number as `get_children` sorts it, then by
/// id; a node before the nodes under it.
fn cmp_outline(a: &[OutlineStep], b: &[OutlineStep]) -> std::cmp::Ordering {
    for ((a_order, a_id), (b_order, b_id)) in a.iter().zip(b) {
        let by_order = match (a_order, b_order) {
            (Some(a), Some(b)) => a.total_cmp(b),
            (a, b) => a.is_some().cmp(&b.is_some()),
        };
        let step = by_order.then_with(|| a_id.cmp(b_id));
        if step.is_ne() {
            return step;
        }
    }
    a.len().cmp(&b.len())
}

/// Why the comments on `from_id` cannot move to `to_id`, when they cannot:
/// `to_id` is a node whose type takes no comments. `None` when `from_id` has
/// no comments, or `to_id` takes them or does not exist (a write naming a
/// missing node fails on its own).
pub(crate) async fn comment_move_refusal(
    conn: &libsql::Connection,
    from_id: &str,
    to_id: &str,
) -> Result<Option<String>> {
    let mut rows = conn
        .query(
            &format!(
                "SELECT 1 FROM relationship r JOIN node c ON c.id = r.in_node \
                 WHERE r.out_node = ?1 AND r.relationship_type = ?2 AND {} LIMIT 1",
                crate::db::schema::is_a_sql("c.node_type", &[crate::models::CoreNodeType::Comment])
            ),
            libsql::params![from_id.to_string(), crate::models::COMMENT_ON],
        )
        .await
        .context("Failed to read whether a node has comments")?;
    if rows.next().await?.is_none() {
        return Ok(None);
    }
    drop(rows);
    let mut rows = conn
        .query(
            "SELECT node_type FROM node WHERE id = ?1",
            libsql::params![to_id.to_string()],
        )
        .await
        .context("Failed to read the type of the node comments move to")?;
    let Some(row) = rows.next().await? else {
        return Ok(None);
    };
    let to_type: String = row.get(0)?;
    drop(rows);
    if SqliteStore::accepts_comments_on(conn, &to_type).await? {
        return Ok(None);
    }
    Ok(Some(format!(
        "Node '{from_id}' has comments, and '{to_id}' is a '{to_type}' node, which takes none"
    )))
}

/// Every comment on a node of `ids` and every reply to those comments or to
/// a comment of `ids`, that is not in `ids`. See [`comment_threads_sql`].
pub(crate) async fn comment_threads_of(
    conn: &libsql::Connection,
    ids: &[String],
) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids_json = serde_json::to_string(ids).context("Failed to encode ids")?;
    let mut rows = conn
        .query(&comment_threads_sql(), libsql::params![ids_json])
        .await
        .context("Failed to collect the comments on nodes being deleted")?;
    let mut threads = Vec::new();
    while let Some(row) = rows.next().await? {
        threads.push(row.get(0)?);
    }
    Ok(threads)
}

/// What deleting `node_id` with its subtree removes: the node, its
/// `has_child` descendants, and the comments on any of them with their
/// replies. Shared by `collect_subtree_ids` and the walk
/// `delete_subtree_atomic` repeats in its transaction, so the two compare
/// the same set.
async fn delete_set(conn: &libsql::Connection, node_id: &str) -> Result<Vec<String>> {
    let mut rows = conn
        .query(
            SUBTREE_DESCENDANTS_SQL,
            libsql::params![node_id.to_string()],
        )
        .await
        .context("Failed to collect subtree descendants")?;
    let mut ids: Vec<String> = vec![node_id.to_string()];
    while let Some(row) = rows.next().await? {
        ids.push(row.get(0)?);
    }
    drop(rows);
    let threads = comment_threads_of(conn, &ids).await?;
    ids.extend(threads);
    Ok(ids)
}

/// The stored rows of `ids`, in no particular order; an id with no row is
/// left out.
async fn nodes_by_ids_on(conn: &libsql::Connection, ids: &[String]) -> Result<Vec<Node>> {
    let mut nodes = Vec::new();
    for chunk in ids.chunks(DELETE_ID_CHUNK) {
        let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{i}")).collect();
        let params: Vec<libsql::Value> = chunk
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();
        let mut rows = conn
            .query(
                &format!(
                    "SELECT * FROM node WHERE id IN ({})",
                    placeholders.join(", ")
                ),
                params,
            )
            .await
            .context("Failed to read nodes to delete")?;
        while let Some(row) = rows.next().await? {
            nodes.push(SqliteStore::row_to_node(&row)?);
        }
    }
    Ok(nodes)
}

/// The edges that hang one node of the JSON array `?1` off another: each
/// row the parent's id, the child's id, the child's sibling order when the
/// edge is a `has_child` edge, and whether it is one. A child hangs off its `has_child` parent,
/// a comment off the node it is on (`comment_on`), and a reply off its
/// comment (`reply_to`). `CROSS JOIN` keeps the id list outside, so each
/// node's edges are found once through the index led by `in_node` and
/// type; the unary `+` keeps `out_node` out of the index key, which would
/// otherwise probe every pair of ids and make a large delete quadratic.
fn delete_set_edges_sql() -> String {
    format!(
        "SELECT CASE WHEN r.relationship_type = 'has_child' THEN r.in_node ELSE r.out_node END, \
                CASE WHEN r.relationship_type = 'has_child' THEN r.out_node ELSE r.in_node END, \
                CASE WHEN r.relationship_type = 'has_child' \
                     THEN json_extract(r.properties, '$.order') END, \
                r.relationship_type = 'has_child' \
         FROM json_each(?1) s CROSS JOIN relationship r \
             ON r.in_node = s.value AND r.relationship_type IN ('has_child', '{comment_on}', '{reply_to}') \
         WHERE +r.out_node IN (SELECT value FROM json_each(?1))",
        comment_on = crate::models::COMMENT_ON,
        reply_to = crate::models::REPLY_TO,
    )
}

/// The stored rows of `ids`, parent first: every node comes after every
/// node of `ids` it hangs off, so a reader that applies the deletes in this
/// order never sees a comment deleted while the node it is on is still
/// there, nor a reply before its comment, nor a child before its parent
/// (both of its parents, when a malformed `has_child` edge gives it two).
/// An id with no row is left out.
///
/// The order is fixed by the data, not by the ids' random values: the nodes
/// that hang off no other node of `ids` come in the order `ids` names them,
/// and each is followed by what hangs off it, depth first, a node coming
/// once the last of its parents has. A node's comments come first, oldest
/// first and then by id, each followed by its replies the same way; then
/// its children in their sibling order, a child with no stored order first,
/// and then by id. Nodes whose edges form a cycle, which no root reaches,
/// come last, the cycle entered at its smallest id. Read before the delete,
/// since the delete removes the edges with the rows.
async fn nodes_parent_first_on(conn: &libsql::Connection, ids: &[String]) -> Result<Vec<Node>> {
    let mut by_id: HashMap<String, Node> = nodes_by_ids_on(conn, ids)
        .await?
        .into_iter()
        .map(|node| (node.id.clone(), node))
        .collect();
    if by_id.len() < 2 {
        return Ok(by_id.into_values().collect());
    }
    let ids_json = serde_json::to_string(ids).context("Failed to encode ids")?;
    let mut rows = conn
        .query(&delete_set_edges_sql(), libsql::params![ids_json])
        .await
        .context("Failed to read the edges of the nodes to delete")?;
    // Per parent: its children, each with whether it is a has_child child,
    // its sibling order and its id. Per child: how many of its parents have
    // not come yet.
    let mut hanging: HashMap<String, Vec<(bool, Option<f64>, String)>> = HashMap::new();
    let mut waiting: HashMap<String, usize> = HashMap::new();
    let mut pairs: HashSet<(String, String)> = HashSet::new();
    while let Some(row) = rows.next().await? {
        let parent: String = row.get(0)?;
        let child: String = row.get(1)?;
        // An order stored as a whole number reads back as an integer.
        let order = edge_order(&row, 2)?;
        if parent == child
            || !by_id.contains_key(&parent)
            || !by_id.contains_key(&child)
            || !pairs.insert((parent.clone(), child.clone()))
        {
            continue;
        }
        let is_child = row.get::<i64>(3)? == 1;
        *waiting.entry(child.clone()).or_default() += 1;
        hanging
            .entry(parent)
            .or_default()
            .push((is_child, order, child));
    }
    drop(rows);
    for children in hanging.values_mut() {
        children.sort_by(|(a_child, a_order, a_id), (b_child, b_order, b_id)| {
            a_child.cmp(b_child).then_with(|| {
                if *a_child {
                    match (a_order, b_order) {
                        (Some(a), Some(b)) => a.total_cmp(b),
                        (a, b) => a.is_some().cmp(&b.is_some()),
                    }
                } else {
                    by_id[a_id].created_at.cmp(&by_id[b_id].created_at)
                }
                .then_with(|| a_id.cmp(b_id))
            })
        });
    }
    // Roots in the order the ids name them; then, for nodes on a cycle that
    // no root reaches, every id in order, each started even though a parent
    // has not come.
    let mut starts: Vec<&String> = ids
        .iter()
        .filter(|id| by_id.contains_key(*id) && !waiting.contains_key(*id))
        .collect();
    let mut rest: Vec<&String> = by_id.keys().collect();
    rest.sort();
    starts.extend(rest);
    let mut ordered: Vec<String> = Vec::with_capacity(by_id.len());
    let mut emitted: HashSet<String> = HashSet::new();
    for start in starts {
        let mut stack = vec![start.clone()];
        while let Some(id) = stack.pop() {
            if !emitted.insert(id.clone()) {
                continue;
            }
            if let Some(children) = hanging.get(&id) {
                for (_, _, child) in children.iter().rev() {
                    let left = waiting.entry(child.clone()).or_default();
                    *left = left.saturating_sub(1);
                    if *left == 0 {
                        stack.push(child.clone());
                    }
                }
            }
            ordered.push(id);
        }
    }
    Ok(ordered
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect())
}

/// Delete the rows of `ids`; their relationship and embedding rows go with
/// them (FK CASCADE).
async fn delete_ids_on(conn: &libsql::Connection, ids: &[String]) -> Result<()> {
    for chunk in ids.chunks(DELETE_ID_CHUNK) {
        let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{i}")).collect();
        let params: Vec<libsql::Value> = chunk
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();
        conn.execute(
            &format!("DELETE FROM node WHERE id IN ({})", placeholders.join(", ")),
            params,
        )
        .await
        .context("Failed to delete nodes")?;
    }
    Ok(())
}

/// Ids per statement, under SQLite's compiled SQLITE_MAX_VARIABLE_NUMBER
/// (32766), as the other bulk store queries chunk.
const DELETE_ID_CHUNK: usize = 900;

fn has_child_cycle_violation(parent_id: &str, child_id: &str) -> anyhow::Error {
    let detail = if parent_id == child_id {
        format!("node '{}' cannot be placed under itself", child_id)
    } else {
        format!(
            "node '{}' cannot be placed under '{}', which is one of its descendants",
            child_id, parent_id
        )
    };
    anyhow::Error::new(super::TreeInvariantViolation::cycle(
        child_id, parent_id, detail,
    ))
}

/// Dedupe `node_ids` and chunk them under SQLite's compiled
/// SQLITE_MAX_VARIABLE_NUMBER (32766) for `may_gain_parent_query`.
fn may_gain_parent_chunks<'a>(node_ids: &[&'a str]) -> Vec<Vec<&'a str>> {
    const ID_CHUNK: usize = 900;
    let mut unique: Vec<&str> = node_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    unique.chunks(ID_CHUNK).map(<[&str]>::to_vec).collect()
}

/// Offenders among `chunk`: non-exempt nodes that already hold a `member_of`
/// edge, by id. A `person` (or a subtype of one) is exempt, resolved through
/// the type's `extends` chain.
fn may_gain_parent_query(chunk: &[&str]) -> (String, Vec<libsql::Value>) {
    let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
    let sql = format!(
        "SELECT n.id FROM node n \
         WHERE n.id IN ({ids}) \
           AND {not_a_person} \
           AND EXISTS(SELECT 1 FROM relationship r \
                      WHERE r.in_node = n.id AND r.relationship_type = 'member_of')",
        ids = placeholders.join(", "),
        not_a_person =
            crate::db::schema::is_not_a_sql("n.node_type", &[crate::models::CoreNodeType::Person]),
    );
    let params = chunk
        .iter()
        .map(|id| libsql::Value::Text(id.to_string()))
        .collect();
    (sql, params)
}

/// The refusal for an offender `may_gain_parent_query` found. `memberships`
/// is the collections it belongs to.
fn may_gain_parent_violation(offender: String, memberships: Vec<String>) -> anyhow::Error {
    let detail = format!(
        "node '{}' holds collection membership ({}) and cannot be moved under a parent — only root nodes may hold collection membership (ADR-059 §2). Remove it from the collection(s) first, or move its root instead.",
        offender,
        memberships.join(", ")
    );
    anyhow::Error::new(super::TreeInvariantViolation::member_of_not_root(
        offender,
        memberships,
        detail,
    ))
}

/// One node's resolved value for one field, from
/// [`SqliteStore::get_effective_field_values_in_tx`].
#[derive(Debug, Clone)]
pub(crate) struct EffectiveFieldValue {
    pub node_id: String,
    pub node_type: String,
    pub field: String,
    /// The property bucket the value was resolved from.
    pub bucket: Option<String>,
    /// `None` when no bucket in the node's scope holds the name.
    pub value: Option<Value>,
}

impl SqliteStore {
    /// Notifies with the default write context: the playbook engine
    /// evaluates its event triggers against the event, and no invariant rule
    /// runs for a store-level write. A writer whose rules already ran
    /// elsewhere writes through `NodeService` with its write context instead.
    pub async fn create_node(
        &self,
        node: Node,
        source: Option<String>,
        playbook_context: Option<crate::db::events::PlaybookExecutionContext>,
    ) -> Result<Node> {
        // Collection-name collisions are suggest-don't-block (ADR-065 posture),
        // never a hard rejection: NodeSpace is local-first, and two offline
        // devices can each validly create a collection with the same name. A
        // hard rejection here would propagate straight out of any caller
        // applying another device's writes through `create_node`, and stall it
        // permanently on a benign duplicate. Detect the collision (if any)
        // BEFORE the insert below so it unambiguously identifies the
        // pre-existing OTHER node, then let the write proceed unconditionally
        // and mark both sides afterward.
        let colliding_collection = if self
            .type_is_a(&node.node_type, crate::models::CoreNodeType::Collection)
            .await?
        {
            self.get_collection_by_name(&node.content).await?
        } else {
            None
        };

        Self::validate_lifecycle_status(&node.lifecycle_status)?;

        let properties = if node.properties.is_null() {
            serde_json::json!({})
        } else {
            node.properties.clone()
        };
        let props_json =
            serde_json::to_string(&properties).context("Failed to serialize properties")?;
        let now = Utc::now().to_rfc3339();

        self.write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                libsql::params![
                    node.id.clone(),
                    node.node_type.clone(),
                    node.content.clone(),
                    props_json,
                    node.title.clone(),
                    node.lifecycle_status.clone(),
                    node.version,
                    now.clone(),
                    now,
                ],
            )
            .await
            .context("Failed to create node")?;

        self.notify(StoreChange {
            operation: StoreOperation::Created,
            node: node.clone(),
            source,
            previous_node: None,
            playbook_context,
            write_context: WriteContext::default(),
        });

        if let Some(existing) = colliding_collection {
            // Best-effort and non-blocking: the node above is already durably
            // written. A marker-write failure must never fail node creation
            // (ADR-065).
            self.mark_collection_name_collision(&node.id, &existing.id)
                .await;
        }

        Ok(node)
    }

    /// Journal a `CollectionNameCollision` conflict record (ADR-068) naming
    /// both sides of a collection-name collision: `new_id` (the node that was
    /// just created/renamed) and `existing_id` (the pre-existing collection
    /// it collides with by name). This is its own `ConflictKind`, distinct
    /// from `UniqueFieldCollision` — it is enforced by a different predicate
    /// (`get_collection_by_name`, not `find_conflicting_unique`), is not
    /// schema-declared, and resolves differently (renaming one collection is
    /// a valid resolution with no analogue for a duplicate person). Errors
    /// are logged and swallowed: the write this follows has already
    /// succeeded and must not be undone by a journal-write failure.
    ///
    /// Called from `create_node` for a collision detected on insert, and also
    /// from `update_node` / `update_node_with_version_check` for a collision
    /// detected on a `content` change that leaves the node (effectively)
    /// collection-typed — i.e. a rename. All three callers detect BEFORE
    /// their write and journal AFTER it, and all three exclude the node's own
    /// id from the pre-write match so a no-op or case-only rename onto itself
    /// never self-journals.
    ///
    /// The collision detection this backs (`get_collection_by_name`, called
    /// by each caller before its write) has a real TOCTOU gap under genuine
    /// concurrent writes that would land on the same name: two concurrent
    /// calls can each run their pre-write lookup before either write lands,
    /// so both see "no collision" and neither gets journaled. This is
    /// accepted as best-effort, same as `UniqueFieldCollision` detection
    /// (conflict-journal-and-resolution.md §4) — a periodic reconciliation
    /// sweep is the backstop, not a tighter lock.
    ///
    /// `get_collection_by_name` itself only matches `lifecycle_status =
    /// 'active'` collections, so a collision against an archived collection
    /// is never detected or journaled by any caller — archiving a collection
    /// frees up its name.
    pub(crate) async fn mark_collection_name_collision(&self, new_id: &str, existing_id: &str) {
        use crate::models::conflict::ConflictKind;

        let mut node_ids = vec![new_id.to_string(), existing_id.to_string()];
        node_ids.sort();

        // Discriminator is the case-folded name (conflict-journal-and-
        // resolution.md §2.3), derived by `normalize_collection_name` — the
        // ASCII-only fold the lookups and the still-holds re-check apply — so
        // a collision detected via either the create or the rename path
        // always derives the same id.
        let name = match self.get_node(new_id).await {
            Ok(Some(node)) => {
                crate::services::collection_service::normalize_collection_name(&node.content)
            }
            _ => {
                // The node we just wrote is unreadable immediately after —
                // should not happen, but journaling nothing is safer than
                // guessing a discriminator that could collide with an
                // unrelated name's conflict id.
                tracing::warn!(
                    node_id = %new_id,
                    "failed to re-read node for collection-name-collision discriminator; skipping journal write"
                );
                return;
            }
        };

        let id = crate::services::node_service::deterministic_conflict_id(
            ConflictKind::CollectionNameCollision,
            &node_ids,
            &name,
        );
        let detail = serde_json::json!({ "name": name });

        if let Err(e) = self
            .record_conflict(
                &id,
                ConflictKind::CollectionNameCollision,
                &node_ids,
                detail,
                None,
            )
            .await
        {
            tracing::warn!(
                new_id = %new_id,
                existing_id = %existing_id,
                error = %e,
                "failed to journal collection-name-collision conflict (triggering write unaffected)"
            );
        }
    }

    /// Notifies with the default write context: the playbook engine
    /// evaluates its event triggers against the event, and no invariant rule
    /// runs for a store-level write. A writer whose rules already ran
    /// elsewhere writes through `NodeService` with its write context instead.
    pub async fn create_child_node_atomic(
        &self,
        parent_id: &str,
        node_type: &str,
        content: &str,
        properties: Value,
        source: Option<String>,
    ) -> Result<Node> {
        let node_id = uuid::Uuid::new_v4().to_string();

        let Some(parent) = self.get_node(parent_id).await? else {
            return Err(anyhow::anyhow!("Parent node not found: {}", parent_id));
        };
        // Both structural rules, before anything is written (ADR-089).
        self.assert_has_child_allowed(
            super::Placed::existing(parent_id, &parent.node_type),
            super::Placed::new_node(node_type),
        )
        .await?;

        self.validate_no_cycle(parent_id, &node_id).await?;

        // Held across the sibling-order read → compute → insert. Without it a
        // concurrent create/move under the same parent reads the same max order
        // and assigns a colliding key. No re-entrancy: nothing below takes the
        // guard again.
        let db = self.write().await;
        Self::validate_node_type(&db, node_type).await?;

        // Get last child order
        let mut rows = db.query(
            "SELECT json_extract(r.properties, '$.order') as ord FROM relationship r WHERE r.in_node = ?1 AND r.relationship_type = 'has_child' ORDER BY json_extract(r.properties, '$.order') DESC LIMIT 1",
            libsql::params![parent_id.to_string()],
        ).await.context("Failed to get last child order")?;

        // distinguish "no siblings" from "a sibling at order <= 0".
        // Fractional ordering legitimately yields orders <= 0 (a prepend gives
        // 0.0, then -1.0…), and `unwrap_or(0.0)` maps a NULL order to 0.0. The old
        // `last_order > 0.0` sentinel misread a lone child at 0.0 as "no children",
        // so the next append also got 1.0 → two siblings collided at 1.0. Track
        // presence as Option and append after the max regardless of sign.
        let last_order: Option<f64> = if let Some(row) = rows.next().await? {
            Some(edge_order(&row, 0)?.unwrap_or(0.0))
        } else {
            None
        };

        let new_order = FractionalOrderCalculator::calculate_order(last_order, None);

        let properties = if properties.is_null() {
            serde_json::json!({})
        } else {
            properties
        };
        let props_json =
            serde_json::to_string(&properties).context("Failed to serialize properties")?;
        let now = Utc::now().to_rfc3339();

        let tx = db
            .transaction()
            .await
            .context("Failed to begin transaction")?;

        tx.execute(
            "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES (?1, ?2, ?3, ?4, NULL, 'active', 1, ?5, ?6)",
            libsql::params![node_id.clone(), node_type.to_string(), content.to_string(), props_json, now.clone(), now.clone()],
        ).await.context("Failed to insert child node")?;

        let rel_id = uuid::Uuid::new_v4().to_string();
        let rel_props = serde_json::json!({"order": new_order}).to_string();
        tx.execute(
            "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
            libsql::params![rel_id, parent_id.to_string(), node_id.clone(), rel_props, now.clone(), now],
        ).await.context("Failed to insert parent-child relationship")?;

        tx.commit().await.context("Failed to commit transaction")?;
        drop(db);

        let node = self
            .get_node(&node_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Node not found after creation: {}", node_id))?;

        self.notify(StoreChange {
            operation: StoreOperation::Created,
            node: node.clone(),
            source,
            previous_node: None,
            playbook_context: None,
            write_context: WriteContext::default(),
        });

        Ok(node)
    }

    /// `_in_tx` twin of [`Self::create_node`] (ADR-069 §1a). Inserts the node
    /// row against `tx` and returns the inserted `Node` directly from its
    /// inputs, rather than reading it back — a read-back through `self.read()`
    /// would use a pooled connection that cannot see this transaction's
    /// uncommitted insert.
    ///
    /// Does **not** call `self.notify` — an event fired here would announce a
    /// write that may still roll back. The caller buffers the equivalent
    /// `StoreChange`/`DomainEvent` and emits it only after the transaction
    /// housing this call commits (ADR-069 §2). Also skips the
    /// collection-name-collision marker `create_node` writes post-insert:
    /// that marker uses `set_property_bool`, which is deliberately excluded
    /// from the transaction boundary (ADR-069 §4) — a caller composing this
    /// method is responsible for calling `mark_collection_name_collision`'s
    /// equivalent itself, after commit, if it needs that behavior.
    ///
    /// The row's `created_at` and `modified_at` are the current time, or the
    /// node's own when `times` is [`CreateTimes::AsGiven`].
    pub(crate) async fn create_node_in_tx(
        tx: &Tx<'_>,
        node: &Node,
        times: CreateTimes,
    ) -> Result<()> {
        Self::validate_lifecycle_status(&node.lifecycle_status)?;

        let properties = if node.properties.is_null() {
            serde_json::json!({})
        } else {
            node.properties.clone()
        };
        let props_json =
            serde_json::to_string(&properties).context("Failed to serialize properties")?;
        let (created_at, modified_at) = match times {
            CreateTimes::Now => {
                let now = Utc::now().to_rfc3339();
                (now.clone(), now)
            }
            CreateTimes::AsGiven => (node.created_at.to_rfc3339(), node.modified_at.to_rfc3339()),
        };

        tx.conn()
            .execute(
                "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                libsql::params![
                    node.id.clone(),
                    node.node_type.clone(),
                    node.content.clone(),
                    props_json,
                    node.title.clone(),
                    node.lifecycle_status.clone(),
                    node.version,
                    created_at,
                    modified_at,
                ],
            )
            .await
            .context("Failed to create node")?;

        Ok(())
    }

    /// `_in_tx` twin of the has_child edge insert inside
    /// [`Self::create_child_node_atomic`] (ADR-069 §1a/S2), generalized to
    /// accept an insert position the way the store's `move_node` does for
    /// its new-parent branch. Assumes `child_id` has no existing `has_child`
    /// edge (true for every caller — a brand-new node) so, unlike
    /// `move_node`, there is nothing to DELETE first: this is an insert-only
    /// analogue of `move_node`'s cross-parent branch.
    ///
    /// `insert_after_sibling_id`: `None` inserts first; `Some(id)` inserts
    /// immediately after that sibling, falling back to last if `id` is not a
    /// current child of `parent_id` (mirrors `move_node`'s same fallback).
    pub(crate) async fn create_has_child_edge_in_tx(
        tx: &Tx<'_>,
        parent_id: &str,
        child_id: &str,
        insert_after_sibling_id: Option<&str>,
    ) -> Result<ChildPlacement> {
        Self::assert_has_child_edges_allowed_in_tx(tx, &[(parent_id, child_id)]).await?;

        let mut rows = tx.conn().query(
            "SELECT out_node, json_extract(properties, '$.order') as ord FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child' ORDER BY json_extract(properties, '$.order') ASC, id ASC",
            libsql::params![parent_id.to_string()],
        ).await.context("Failed to get sibling relationships")?;

        // Read in `respread_children`'s `(order, id)` sequence so a sibling's
        // index here is its rank there.
        let mut siblings: Vec<(String, f64)> = Vec::new();
        while let Some(row) = rows.next().await? {
            let sibling_id: String = row.get(0)?;
            let ord = edge_order(&row, 1)?;
            siblings.push((sibling_id, ord.unwrap_or(0.0)));
        }

        let mut respread = Vec::new();
        let new_order = if let Some(after_id) = insert_after_sibling_id {
            if let Some(after_index) = siblings.iter().position(|(id, _)| id == after_id) {
                let prev_order = siblings[after_index].1;
                let next_order = siblings.get(after_index + 1).map(|(_, o)| *o);
                match next_order {
                    Some(next) if next - prev_order < FractionalOrderCalculator::MIN_GAP => {
                        // Repeated inserts at one anchor halve this gap each time;
                        // re-spread the siblings before it collapses into a
                        // duplicate key — `move_node`'s same safeguard, run on
                        // `tx` so it commits or rolls back with the insert. The
                        // anchor at index `i` now holds key `i + 1`.
                        respread = Self::respread_children(tx.conn(), parent_id).await?;
                        let anchor_order = (after_index + 1) as f64;
                        FractionalOrderCalculator::calculate_order(
                            Some(anchor_order),
                            Some(anchor_order + 1.0),
                        )
                    }
                    _ => FractionalOrderCalculator::calculate_order(Some(prev_order), next_order),
                }
            } else {
                let last = siblings.last().map(|(_, o)| *o);
                FractionalOrderCalculator::calculate_order(last, None)
            }
        } else {
            let first = siblings.first().map(|(_, o)| *o);
            FractionalOrderCalculator::calculate_order(None, first)
        };

        let rel_id = uuid::Uuid::new_v4().to_string();
        let rel_props = serde_json::json!({"order": new_order}).to_string();
        let now = Utc::now().to_rfc3339();
        tx.conn()
            .execute(
                "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
                libsql::params![rel_id, parent_id.to_string(), child_id.to_string(), rel_props, now.clone(), now],
            )
            .await
            .context("Failed to insert parent-child relationship")?;

        Ok(ChildPlacement {
            order: new_order,
            respread,
        })
    }

    /// `_in_tx` twin of [`Self::get_node`] (ADR-069 §1a). Reads via `tx.conn()`
    /// rather than `self.read()`'s pooled reader connection, so it sees this
    /// transaction's own uncommitted writes (e.g. a node inserted earlier in
    /// the same transaction via `create_node_in_tx`) — the pooled reader
    /// cannot see those until commit. Needed by invariant-rule action
    /// execution (ADR-060 §1): an invariant rule's action very often targets
    /// the very node whose creation triggered it, which exists only inside
    /// this transaction until commit.
    /// Write a node's derived `title` alone, if the node is still at
    /// `expected_version`. `title` is an index column derived from content and
    /// rootness, not user data, so it bumps neither `version` nor `modified_at`
    /// and emits no event; the `node_title_fts` update trigger keeps the index
    /// in step.
    ///
    /// No event is needed because the only caller re-derives a title after a
    /// rootness change, and rootness never changes a title the UI renders: the
    /// UI reads `node.title` only for templated types (whose title ignores
    /// rootness) or as a `title || content` fallback, which a root/child flip
    /// leaves showing the same text. Emitting `NodeUpdated` or bumping the
    /// version here would instead turn every move into an OCC conflict for any
    /// client holding the node.
    ///
    /// The version guard makes the write lose to a concurrent content update
    /// rather than overwrite that update's own (current) title with one derived
    /// from the content read before it.
    pub async fn set_title(
        &self,
        id: &str,
        title: Option<&str>,
        expected_version: i64,
    ) -> Result<()> {
        self.write()
            .await
            .execute(
                "UPDATE node SET title = ?1 WHERE id = ?2 AND version = ?3",
                libsql::params![title.map(str::to_string), id.to_string(), expected_version],
            )
            .await
            .context("Failed to set title")?;
        Ok(())
    }

    /// `_in_tx` twin of [`Self::set_title`].
    pub(crate) async fn set_title_in_tx(tx: &Tx<'_>, id: &str, title: Option<&str>) -> Result<()> {
        tx.conn()
            .execute(
                "UPDATE node SET title = ?1 WHERE id = ?2",
                libsql::params![title.map(str::to_string), id.to_string()],
            )
            .await
            .context("Failed to set title")?;
        Ok(())
    }

    pub(crate) async fn get_node_in_tx(tx: &Tx<'_>, id: &str) -> Result<Option<Node>> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT * FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to query node")?;

        if let Some(row) = rows.next().await? {
            Ok(Some(Self::row_to_node(&row)?))
        } else {
            Ok(None)
        }
    }

    pub async fn get_node(&self, id: &str) -> Result<Option<Node>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT * FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to query node")?;

        if let Some(row) = rows.next().await? {
            Ok(Some(Self::row_to_node(&row)?))
        } else {
            Ok(None)
        }
    }

    /// The ids that start with `prefix`, in id order, at most `limit` of
    /// them. `prefix` is compared as stored, case and all.
    ///
    /// Read as a range on the primary key (`prefix` up to `prefix` with its
    /// last character raised by one), so the lookup is an index seek and
    /// never a scan of every id.
    pub async fn node_ids_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        let mut upper: Vec<char> = prefix.chars().collect();
        let Some(last) = upper.pop() else {
            return Ok(Vec::new());
        };
        let Some(raised) = char::from_u32(last as u32 + 1) else {
            return Ok(Vec::new());
        };
        upper.push(raised);
        let upper: String = upper.into_iter().collect();
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT id FROM node WHERE id >= ?1 AND id < ?2 ORDER BY id LIMIT ?3",
                libsql::params![prefix.to_string(), upper, limit as i64],
            )
            .await
            .context("Failed to look up an id prefix")?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get::<String>(0)?);
        }
        Ok(ids)
    }

    pub async fn node_exists(&self, id: &str) -> Result<bool> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT 1 FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to check node existence")?;
        Ok(rows.next().await?.is_some())
    }

    /// The schema nodes among `ids`. Filters in SQL so an ordinary content subtree
    /// reads no rows — the caller only needs the (rare) schemas.
    async fn schema_nodes_among(&self, ids: &[String]) -> Result<Vec<Node>> {
        const ID_CHUNK: usize = 900;
        let mut schemas = Vec::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let sql = format!(
                "SELECT * FROM node WHERE {} AND id IN ({})",
                crate::db::schema::is_exactly_sql("node_type", crate::models::CoreNodeType::Schema),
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
                .context("Failed to find schemas in subtree")?;
            while let Some(row) = rows.next().await? {
                schemas.push(Self::row_to_node(&row)?);
            }
        }
        Ok(schemas)
    }

    pub async fn get_nodes_by_ids(&self, ids: &[String]) -> Result<HashMap<String, Node>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        // Chunk under SQLite's compiled SQLITE_MAX_VARIABLE_NUMBER (32766); a large
        // `IN (...)` would otherwise fail outright (a directory import can list
        // thousands of files). Mirrors the chunking in the other bulk store queries.
        const ID_CHUNK: usize = 900;
        let mut result = HashMap::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let sql = format!(
                "SELECT * FROM node WHERE id IN ({})",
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
                .context("Failed to batch query nodes")?;

            while let Some(row) = rows.next().await? {
                let node = Self::row_to_node(&row)?;
                result.insert(node.id.clone(), node);
            }
        }
        Ok(result)
    }

    pub async fn update_node(
        &self,
        id: &str,
        update: NodeUpdate,
        source: Option<String>,
        write_context: WriteContext,
    ) -> Result<Node> {
        self.update_node_authored(id, update, source, write_context, None)
            .await
    }

    /// [`Self::update_node`] by `author`: in the update's own transaction,
    /// the node's `modified_by` link moves to `author` (see
    /// `record_authors_in_tx`). `None` records no author.
    pub(crate) async fn update_node_authored(
        &self,
        id: &str,
        update: NodeUpdate,
        source: Option<String>,
        write_context: WriteContext,
        author: Option<&str>,
    ) -> Result<Node> {
        if let Some(ref status) = update.lifecycle_status {
            Self::validate_lifecycle_status(status)?;
        }

        let current = self
            .get_node(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Node not found: {}", id))?;

        let updated_content = update.content.unwrap_or_else(|| current.content.clone());
        let updated_node_type = update.node_type.unwrap_or(current.node_type.clone());

        // Rename-path collision detection, mirroring create_node's suggest-
        // don't-block posture (see mark_collection_name_collision's doc
        // comment): a sync-applied update that changes a collection's
        // `content` to a name already used by a DIFFERENT local collection is
        // detected here BEFORE the write, then both sides are marked after it
        // succeeds. Only triggered when content is actually changing on an
        // (effectively) collection-typed node — a no-op rename (including a
        // case-only one, which would otherwise match itself) or a
        // non-content update never re-checks or re-marks.
        //
        // Self-exclusion is a post-query `.filter`, not a SQL-level `id !=`
        // (unlike `find_conflicting_unique`'s `exclude_id`), because
        // `get_collection_by_name` has no exclude param — widening its
        // signature is out of scope here (it has several other callers; see
        // its own doc comment). This is provably safe despite the unordered
        // `LIMIT 1`: a self-match can only occur when this row's OLD title,
        // lowercased, already equals the NEW content — which means any THIRD
        // row also matching the new content necessarily already matched the
        // OLD title too, so a genuine collision was already detectable (and
        // would already have been marked) before this rename, not newly
        // hidden by filtering out the self-match here.
        let colliding_collection = if updated_content != current.content
            && self
                .type_is_a(&updated_node_type, crate::models::CoreNodeType::Collection)
                .await?
        {
            self.get_collection_by_name(&updated_content)
                .await?
                .filter(|existing| existing.id != id)
        } else {
            None
        };

        let properties_update = if let Some(ref updated_props) = update.properties {
            let mut merged = current.properties.as_object().cloned().unwrap_or_default();
            if let Some(new_props) = updated_props.as_object() {
                for (key, value) in new_props {
                    merged.insert(key.clone(), value.clone());
                }
            }
            Some(serde_json::Value::Object(merged))
        } else {
            None
        };

        let now = Utc::now().to_rfc3339();

        // One guard across the whole update, AND every statement below runs
        // inside one SQL transaction (not just under the guard): the guard alone
        // only serializes this store's own callers against each other — it does
        // nothing for a concurrent READER, which runs on a separate pooled
        // connection (see `read()`) that isn't gated by this mutex at all. Absent
        // a real transaction, each `execute` below autocommits the instant it
        // runs, so a reader landing between them (or a crash / driver error
        // landing between them) would see — or durably persist — content and
        // properties already updated but title or lifecycle_status still stale.
        // Wrapping them in `db.transaction()` + `commit()` makes the whole
        // update atomic and invisible to readers until it lands as one unit; an
        // error on any statement drops `tx` without committing, which rolls the
        // whole thing back rather than leaving a half-updated row.
        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin update_node transaction")?;
        let previous_type = Self::stored_node_type(&tx, id).await?;

        if let Some(ref props) = properties_update {
            let props_json =
                serde_json::to_string(props).context("Failed to serialize properties")?;
            tx.execute(
                "UPDATE node SET content = ?1, node_type = ?2, properties = ?3 WHERE id = ?4",
                libsql::params![
                    updated_content.clone(),
                    updated_node_type.clone(),
                    props_json,
                    id.to_string()
                ],
            )
            .await
            .context("Failed to update node")?;
        } else {
            tx.execute(
                "UPDATE node SET content = ?1, node_type = ?2 WHERE id = ?3",
                libsql::params![
                    updated_content.clone(),
                    updated_node_type.clone(),
                    id.to_string()
                ],
            )
            .await
            .context("Failed to update node")?;
        }

        if let Some(title) = update.title {
            tx.execute(
                "UPDATE node SET title = ?1 WHERE id = ?2",
                libsql::params![title, id.to_string()],
            )
            .await
            .context("Failed to update title")?;
        }

        if let Some(status) = update.lifecycle_status {
            Self::leave_vector_index_if_archiving(&tx, id, Some(&status)).await?;
            tx.execute(
                "UPDATE node SET lifecycle_status = ?1 WHERE id = ?2",
                libsql::params![status, id.to_string()],
            )
            .await
            .context("Failed to update lifecycle_status")?;
        }

        // Exactly one version/modified_at bump per call, in its own statement
        // decoupled from which of the field groups above actually ran — so a
        // title-only or lifecycle_status-only update bumps OCC state the same
        // way a content/properties update does, instead of that guarantee
        // depending on the content statement happening to always execute.
        tx.execute(
            "UPDATE node SET version = version + 1, modified_at = ?1 WHERE id = ?2",
            libsql::params![now.clone(), id.to_string()],
        )
        .await
        .context("Failed to bump node version")?;

        if let Some(author) = author {
            Self::move_modified_by(&tx, id, author, &now).await?;
        }

        // Under the guard, before anything after the write can fail or be
        // cancelled.
        self.end_tool_approval(id, previous_type.as_deref(), &updated_node_type);
        tx.commit()
            .await
            .context("Failed to commit update_node transaction")?;

        // Released before the read-back and before `mark_collection_name_
        // collision`, which takes the guard itself (it is not re-entrant).
        drop(db);

        let updated_node = self
            .get_node(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Node not found after update"))?;

        self.notify(StoreChange {
            operation: StoreOperation::Updated,
            node: updated_node.clone(),
            source,
            previous_node: None,
            playbook_context: None,
            write_context,
        });

        if let Some(existing) = colliding_collection {
            // Best-effort and non-blocking, same posture as create_node's call
            // site: the update above is already durably written.
            self.mark_collection_name_collision(id, &existing.id).await;
        }

        Ok(updated_node)
    }

    /// `_in_tx` twin of [`Self::update_node`] (ADR-069 §1a/S3). No OCC — same
    /// contract as the non-`_in_tx` method. Run against the caller's `tx`
    /// instead of opening its own, so `update_node_unchecked_in_tx` (the
    /// `NodeService`-level caller) can land this write in the same
    /// transaction as `rename_schema_field_in_tx`'s data migration (closing
    /// F3: a failure in either step now rolls back both). Does not notify or
    /// mark collection-name collisions; the caller buffers the equivalent
    /// event and handles the marker post-commit.
    pub(crate) async fn update_node_in_tx(tx: &Tx<'_>, id: &str, update: NodeUpdate) -> Result<()> {
        if let Some(ref status) = update.lifecycle_status {
            Self::validate_lifecycle_status(status)?;
        }

        let mut rows = tx
            .conn()
            .query(
                "SELECT * FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to query node")?;
        let current = match rows.next().await? {
            Some(row) => Self::row_to_node(&row)?,
            None => return Err(anyhow::anyhow!("Node not found: {}", id)),
        };

        let updated_content = update.content.unwrap_or_else(|| current.content.clone());
        let updated_node_type = update.node_type.unwrap_or(current.node_type.clone());

        let properties_update = if let Some(ref updated_props) = update.properties {
            let mut merged = current.properties.as_object().cloned().unwrap_or_default();
            if let Some(new_props) = updated_props.as_object() {
                for (key, value) in new_props {
                    merged.insert(key.clone(), value.clone());
                }
            }
            Some(serde_json::Value::Object(merged))
        } else {
            None
        };

        let now = Utc::now().to_rfc3339();

        if let Some(ref props) = properties_update {
            let props_json =
                serde_json::to_string(props).context("Failed to serialize properties")?;
            tx.conn()
                .execute(
                    "UPDATE node SET content = ?1, node_type = ?2, properties = ?3 WHERE id = ?4",
                    libsql::params![
                        updated_content.clone(),
                        updated_node_type.clone(),
                        props_json,
                        id.to_string()
                    ],
                )
                .await
                .context("Failed to update node")?;
        } else {
            tx.conn()
                .execute(
                    "UPDATE node SET content = ?1, node_type = ?2 WHERE id = ?3",
                    libsql::params![
                        updated_content.clone(),
                        updated_node_type.clone(),
                        id.to_string()
                    ],
                )
                .await
                .context("Failed to update node")?;
        }

        if let Some(title) = update.title {
            tx.conn()
                .execute(
                    "UPDATE node SET title = ?1 WHERE id = ?2",
                    libsql::params![title, id.to_string()],
                )
                .await
                .context("Failed to update title")?;
        }

        if let Some(status) = update.lifecycle_status {
            Self::leave_vector_index_if_archiving(tx.conn(), id, Some(&status)).await?;
            tx.conn()
                .execute(
                    "UPDATE node SET lifecycle_status = ?1 WHERE id = ?2",
                    libsql::params![status, id.to_string()],
                )
                .await
                .context("Failed to update lifecycle_status")?;
        }

        tx.conn()
            .execute(
                "UPDATE node SET version = version + 1, modified_at = ?1 WHERE id = ?2",
                libsql::params![now, id.to_string()],
            )
            .await
            .context("Failed to bump node version")?;

        Ok(())
    }

    /// Notifies with the default write context: the playbook engine
    /// evaluates its event triggers against the event, and no invariant rule
    /// runs for a store-level write. A writer whose rules already ran
    /// elsewhere writes through `NodeService` with its write context instead.
    pub async fn switch_node_type_atomic(
        &self,
        node_id: &str,
        new_type: &str,
        new_properties: Value,
        source: Option<String>,
    ) -> Result<Node> {
        let new_properties = if new_properties.is_null() {
            serde_json::json!({})
        } else {
            new_properties
        };
        let props_json =
            serde_json::to_string(&new_properties).context("Failed to serialize properties")?;
        let now = Utc::now().to_rfc3339();

        let db = self.write().await;
        Self::validate_node_type(&db, new_type).await?;
        let previous_type = Self::stored_node_type(&db, node_id).await?;
        // Ended and saved before the write that causes it: a kill between the
        // two cannot leave approvals live under the changed type. A write that
        // then fails has ended them needlessly, which only asks the person
        // again.
        self.end_tool_approval(node_id, previous_type.as_deref(), new_type);
        db.execute(
            "UPDATE node SET node_type = ?1, properties = ?2, version = version + 1, modified_at = ?3 WHERE id = ?4",
            libsql::params![new_type.to_string(), props_json, now, node_id.to_string()],
        )
        .await
        .context("Failed to switch node type")?;
        drop(db);

        let node = self
            .get_node(node_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Node not found after type switch: {}", node_id))?;

        self.notify(StoreChange {
            operation: StoreOperation::Updated,
            node: node.clone(),
            source,
            previous_node: None,
            playbook_context: None,
            write_context: WriteContext::default(),
        });

        Ok(node)
    }

    /// Version of the REAL persisted `node` row, or `None` if no such row exists.
    /// Unlike `get_node`, this does NOT virtualize a date-page node — so a
    /// concurrently-deleted date page reports `None`, not a phantom version 1.
    /// Used to disambiguate a no-op version-checked update.
    pub async fn persisted_version(&self, id: &str) -> Result<Option<i64>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT version FROM node WHERE id = ?1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to read persisted node version")?;
        Ok(match rows.next().await? {
            Some(row) => Some(row.get::<i64>(0)?),
            None => None,
        })
    }

    pub async fn update_node_with_version_check(
        &self,
        id: &str,
        expected_version: i64,
        update: NodeUpdate,
        source: Option<String>,
        write_context: WriteContext,
        playbook_context: Option<crate::db::events::PlaybookExecutionContext>,
    ) -> Result<Option<Node>> {
        if let Some(ref status) = update.lifecycle_status {
            Self::validate_lifecycle_status(status)?;
        }

        let current = self
            .get_node(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Node not found: {}", id))?;

        let previous_node = current.clone();
        let new_version = expected_version + 1;

        let updated_content = update.content.unwrap_or(current.content);
        let updated_node_type = update.node_type.unwrap_or(current.node_type.clone());

        // Rename-path collision detection — see the equivalent block in
        // `update_node` and `mark_collection_name_collision`'s doc comment.
        // Compares against `previous_node` (cloned above, before `current`
        // was partially moved from) rather than `current` directly.
        let colliding_collection = if updated_content != previous_node.content
            && self
                .type_is_a(&updated_node_type, crate::models::CoreNodeType::Collection)
                .await?
        {
            self.get_collection_by_name(&updated_content)
                .await?
                .filter(|existing| existing.id != id)
        } else {
            None
        };

        let updated_props = match update.properties {
            Some(p) => serde_json::to_string(&p).context("Failed to serialize properties")?,
            None => serde_json::to_string(&current.properties)
                .context("Failed to serialize current properties")?,
        };
        let updated_title = match update.title {
            Some(t) => t,          // Some(Some(x)) sets, Some(None) clears
            None => current.title, // None means no change
        };
        let updated_status = update
            .lifecycle_status
            .unwrap_or(current.lifecycle_status.clone());
        let now = Utc::now().to_rfc3339();

        // One transaction, so an archiving write and the removal of the
        // node's vectors land together or not at all.
        let written_type = updated_node_type.clone();
        let rows_affected = {
            let db = self.write().await;
            let tx = db
                .transaction()
                .await
                .context("Failed to begin update_node_with_version_check transaction")?;
            let previous_type = Self::stored_node_type(&tx, id).await?;
            let rows_affected = tx.execute(
                "UPDATE node SET content = ?1, node_type = ?2, properties = ?3, title = ?4, lifecycle_status = ?5, version = ?6, modified_at = ?7 WHERE id = ?8 AND version = ?9",
                libsql::params![updated_content, updated_node_type, updated_props, updated_title, updated_status.clone(), new_version, now, id.to_string(), expected_version],
            ).await.context("Failed to update node with version check")?;
            if rows_affected > 0 {
                Self::leave_vector_index_if_archiving(&tx, id, Some(&updated_status)).await?;
                // Under the guard, before anything after the write can fail
                // or be cancelled.
                self.end_tool_approval(id, previous_type.as_deref(), &written_type);
            }
            tx.commit()
                .await
                .context("Failed to commit update_node_with_version_check transaction")?;
            rows_affected
        };

        if rows_affected == 0 {
            return Ok(None);
        }

        let node = self
            .get_node(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Node not found after update"))?;

        self.notify(StoreChange {
            operation: StoreOperation::Updated,
            node: node.clone(),
            source,
            previous_node: Some(previous_node),
            playbook_context,
            write_context,
        });

        if let Some(existing) = colliding_collection {
            // Best-effort and non-blocking, same posture as create_node's call
            // site. Only reached when rows_affected != 0 above, i.e. the
            // version check actually succeeded and the write landed.
            self.mark_collection_name_collision(id, &existing.id).await;
        }

        Ok(Some(node))
    }

    /// `_in_tx` twin of [`Self::update_node_with_version_check`] (ADR-069
    /// §1a/§3). The pre-read and the version-gated `UPDATE` both run against
    /// `tx`, so the OCC check is sound against this transaction's own view —
    /// no TOCTOU window between reading `current` and writing, since nothing
    /// else can observe or mutate this row mid-transaction.
    ///
    /// Returns `Ok(None)` on a version mismatch (rows_affected == 0), exactly
    /// like the non-`_in_tx` method — this is a normal, expected outcome the
    /// caller surfaces as `NodeServiceError::VersionConflict`, never as
    /// `TransactionFailed` (ADR-069 §2a). Does not notify or mark
    /// collection-name collisions; the caller buffers the equivalent event
    /// and handles the marker post-commit, same posture as
    /// `create_node_in_tx`.
    /// `Ok(Ok(node))` on success, `Ok(Err(actual_version))` on an OCC
    /// mismatch — the real persisted version at the time of the check, not
    /// a guess, so a caller building `NodeServiceError::VersionConflict` can
    /// report a genuine value instead of fabricating one (e.g.
    /// `expected_version + 1`, which is wrong the instant more than one
    /// concurrent writer has landed since `expected_version`).
    pub(crate) async fn update_node_with_version_check_in_tx(
        tx: &Tx<'_>,
        id: &str,
        expected_version: i64,
        update: NodeUpdate,
    ) -> Result<std::result::Result<Node, i64>> {
        if let Some(ref status) = update.lifecycle_status {
            Self::validate_lifecycle_status(status)?;
        }

        let mut rows = tx
            .conn()
            .query(
                "SELECT * FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to query node")?;
        let current = match rows.next().await? {
            Some(row) => Self::row_to_node(&row)?,
            None => return Err(anyhow::anyhow!("Node not found: {}", id)),
        };

        if current.version != expected_version {
            return Ok(Err(current.version));
        }

        let new_version = expected_version + 1;
        let updated_content = update.content.unwrap_or(current.content);
        let updated_node_type = update.node_type.unwrap_or(current.node_type.clone());
        let updated_props = match update.properties {
            Some(p) => serde_json::to_string(&p).context("Failed to serialize properties")?,
            None => serde_json::to_string(&current.properties)
                .context("Failed to serialize current properties")?,
        };
        let updated_title = match update.title {
            Some(t) => t,
            None => current.title,
        };
        let updated_status = update
            .lifecycle_status
            .unwrap_or(current.lifecycle_status.clone());
        let now = Utc::now().to_rfc3339();

        let rows_affected = tx.conn().execute(
            "UPDATE node SET content = ?1, node_type = ?2, properties = ?3, title = ?4, lifecycle_status = ?5, version = ?6, modified_at = ?7 WHERE id = ?8 AND version = ?9",
            libsql::params![updated_content, updated_node_type, updated_props, updated_title, updated_status.clone(), new_version, now, id.to_string(), expected_version],
        ).await.context("Failed to update node with version check")?;
        if rows_affected > 0 {
            Self::leave_vector_index_if_archiving(tx.conn(), id, Some(&updated_status)).await?;
        }

        if rows_affected == 0 {
            // Lost a race between the read above and this UPDATE, inside the
            // same transaction — vanishingly unlikely (nothing else can
            // observe or mutate this row mid-transaction) but report the
            // pre-write snapshot's version rather than fabricate one, since
            // it is at least a real value this call observed.
            return Ok(Err(current.version));
        }

        let mut rows = tx
            .conn()
            .query(
                "SELECT * FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to query node after update")?;
        let node = match rows.next().await? {
            Some(row) => Self::row_to_node(&row)?,
            None => return Err(anyhow::anyhow!("Node not found after update")),
        };

        Ok(Ok(node))
    }

    pub async fn delete_node(
        &self,
        id: &str,
        source: Option<String>,
        write_context: WriteContext,
    ) -> Result<DeleteResult> {
        let node = match self.get_node(id).await? {
            Some(n) => n,
            None => {
                return Ok(DeleteResult {
                    existed: false,
                    deleted_count: 0,
                })
            }
        };

        self.assert_schema_deletable(&node).await?;

        // The node goes with the comments on it and their replies, in one
        // transaction. FK CASCADE handles relationship and embedding deletion.
        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin node delete transaction")?;
        let mut ids = vec![id.to_string()];
        ids.extend(comment_threads_of(&tx, &ids).await?);
        let deleted = nodes_parent_first_on(&tx, &ids).await?;
        delete_ids_on(&tx, &ids)
            .await
            .context("Failed to delete node")?;
        tx.commit()
            .await
            .context("Failed to commit node delete transaction")?;
        drop(db);

        let deleted_count = deleted.len() as u64;
        for node in deleted {
            self.notify(StoreChange {
                operation: StoreOperation::Deleted,
                node,
                source: source.clone(),
                previous_node: None,
                playbook_context: None,
                write_context,
            });
        }

        Ok(DeleteResult {
            existed: true,
            deleted_count,
        })
    }

    /// Atomically delete multiple nodes in a SINGLE transaction. Either
    /// every existing target row is removed or none are — a mid-batch failure rolls
    /// the whole thing back, so a caller that gets `Err` can rely on nothing having
    /// been deleted. FK CASCADE removes each node's relationships + embeddings (same
    /// as `delete_node`); the comments on each node and their replies are deleted with
    /// it; children not in `ids` are left in place (edges cascade).
    /// Emits one `Deleted` notification per node that existed, AFTER commit, each
    /// after the node it hangs off (see `nodes_parent_first_on`). Returns the nodes
    /// that were deleted, in that order.
    pub async fn bulk_delete(
        &self,
        ids: &[String],
        source: Option<String>,
        write_context: WriteContext,
    ) -> Result<Vec<Node>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        // Snapshot the rows that actually exist (for the post-commit notifications).
        let existing = self.get_nodes_by_ids(ids).await?;
        let to_delete: Vec<Node> = ids
            .iter()
            .filter_map(|id| existing.get(id).cloned())
            .collect();
        if to_delete.is_empty() {
            return Ok(vec![]);
        }

        for node in &to_delete {
            self.assert_schema_deletable(node).await?;
        }

        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin bulk delete transaction")?;
        // The comments on the batch and their replies go with it. All chunks
        // execute against this same `tx`, so a failure partway through rolls
        // back the whole batch rather than leaving it half-deleted.
        let mut ids: Vec<String> = to_delete.iter().map(|n| n.id.clone()).collect();
        let threads = comment_threads_of(&tx, &ids).await?;
        ids.extend(threads);
        let to_delete = nodes_parent_first_on(&tx, &ids).await?;
        delete_ids_on(&tx, &ids)
            .await
            .context("Failed to delete nodes in bulk")?;
        tx.commit()
            .await
            .context("Failed to commit bulk delete transaction")?;
        drop(db);

        for node in &to_delete {
            self.notify(StoreChange {
                operation: StoreOperation::Deleted,
                node: node.clone(),
                source: source.clone(),
                previous_node: None,
                playbook_context: None,
                write_context,
            });
        }
        Ok(to_delete)
    }

    /// Walk `has_child` recursively from `node_id` and return the target followed by every
    /// descendant id, then the comments on any of them with their replies. Used both by
    /// `delete_subtree_atomic` (to know what to delete) and by a pre-delete access gate (to
    /// know what to check access for) — computed once and shared so the two never see
    /// different sets.
    pub async fn collect_subtree_ids(&self, node_id: &str) -> Result<Vec<String>> {
        let conn = self.read().await?;
        delete_set(conn.connection(), node_id).await
    }

    /// The comments on `node_id`, oldest first and then by id, each with its
    /// `comment_on` edge's stored fields.
    pub async fn get_comments_on(&self, node_id: &str) -> Result<Vec<(Node, Value)>> {
        let conn = self.read().await?;
        let mut rows = conn
            .query(
                &format!(
                    "SELECT n.*, r.properties AS comment_on_properties \
                     FROM relationship r JOIN node n ON n.id = r.in_node \
                     WHERE r.out_node = ?1 AND r.relationship_type = ?2 AND {} \
                     ORDER BY n.created_at, n.id",
                    crate::db::schema::is_a_sql(
                        "n.node_type",
                        &[crate::models::CoreNodeType::Comment]
                    )
                ),
                libsql::params![node_id.to_string(), crate::models::COMMENT_ON],
            )
            .await
            .context("Failed to read the comments on a node")?;
        let mut comments = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = Self::row_to_node(&row)?;
            let edge: String = row
                .get(row.column_count() - 1)
                .context("Failed to read a comment's comment_on fields")?;
            let edge: Value = serde_json::from_str(&edge)
                .context("A comment's comment_on fields are not JSON")?;
            comments.push((node, edge));
        }
        Ok(comments)
    }

    /// The comments on `root_id` and on every `has_child` descendant of it,
    /// read in one query, each with the id of the node it is on and its
    /// `comment_on` edge's stored fields, in outline order: the comments on
    /// `root_id` first, then those on each node under it as the outline
    /// lists them, depth first in sibling order. On one node, range comments
    /// come before whole-node ones, then oldest first, then by id.
    pub async fn get_comments_under(&self, root_id: &str) -> Result<Vec<(Node, String, Value)>> {
        let conn = self.read().await?;
        let mut rows = conn
            .query(&comments_under_sql(), libsql::params![root_id.to_string()])
            .await
            .context("Failed to read the comments under a node")?;
        let mut comments = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = Self::row_to_node(&row)?;
            let columns = row.column_count();
            let target_id: String = row
                .get(columns - 3)
                .context("Failed to read the node a comment is on")?;
            let path: String = row
                .get(columns - 2)
                .context("Failed to read the outline path of a commented node")?;
            let path: Vec<OutlineStep> = serde_json::from_str(&path)
                .context("A commented node's outline path is not a list of orders and ids")?;
            let edge: String = row
                .get(columns - 1)
                .context("Failed to read a comment's comment_on fields")?;
            let edge: Value = serde_json::from_str(&edge)
                .context("A comment's comment_on fields are not JSON")?;
            comments.push((path, node, target_id, edge));
        }
        let whole_node = |edge: &Value| edge.as_object().is_none_or(|fields| fields.is_empty());
        comments.sort_by(|(a_path, a, _, a_edge), (b_path, b, _, b_edge)| {
            cmp_outline(a_path, b_path)
                .then_with(|| whole_node(a_edge).cmp(&whole_node(b_edge)))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(comments
            .into_iter()
            .map(|(_, node, target_id, edge)| (node, target_id, edge))
            .collect())
    }

    /// How many comments are on `node_id`, and how many replies those
    /// comments have, read without their text.
    pub async fn count_comments_on(&self, node_id: &str) -> Result<(u64, u64)> {
        let conn = self.read().await?;
        let mut rows = conn
            .query(
                &format!(
                    "WITH comments AS ( \
                         SELECT r.in_node AS id FROM relationship r JOIN node n ON n.id = r.in_node \
                         WHERE r.out_node = ?1 AND r.relationship_type = ?2 AND {} \
                     ) \
                     SELECT (SELECT COUNT(*) FROM comments), \
                            (SELECT COUNT(*) FROM relationship c \
                             WHERE c.relationship_type = ?3 \
                               AND c.out_node IN (SELECT id FROM comments))",
                    crate::db::schema::is_a_sql(
                        "n.node_type",
                        &[crate::models::CoreNodeType::Comment]
                    )
                ),
                libsql::params![
                    node_id.to_string(),
                    crate::models::COMMENT_ON,
                    crate::models::REPLY_TO
                ],
            )
            .await
            .context("Failed to count the comments on a node")?;
        let row = rows
            .next()
            .await?
            .context("Counting the comments on a node returned no row")?;
        let comments: i64 = row.get(0).context("Failed to read the comment count")?;
        let replies: i64 = row.get(1).context("Failed to read the reply count")?;
        Ok((comments as u64, replies as u64))
    }

    /// Atomically delete a node and its entire `has_child` subtree in a single transaction.
    ///
    /// **OCC contract:** Version-checks only the target node at `expected_version`. Descendants
    /// are removed unconditionally inside the same transaction. A target version mismatch rolls
    /// back the entire transaction — no partial deletion is possible.
    ///
    /// **Event emission:** Emits one `NodeDeleted` notification per deleted node (target +
    /// every descendant) after the commit, so the frontend store reconciles each removal,
    /// each after the node it hangs off (see `nodes_parent_first_on`).
    ///
    /// `subtree_ids`: the target + all descendants, as previously computed by
    /// `collect_subtree_ids`, the set a caller's pre-delete access gate checked. The caller
    /// collects it before the write guard, so a move can change the subtree before this runs;
    /// a move bumps only the moved node, so the target's version cannot show it. The subtree
    /// is therefore walked again inside the transaction, and the delete runs only when that
    /// walk finds exactly `subtree_ids`. Otherwise nothing is deleted and the outcome is
    /// [`SubtreeDeleteOutcome::SubtreeChanged`]: deleting the stale set would remove a node
    /// moved out of the subtree and leave one moved into it behind as a root.
    ///
    /// `comments_to`: for a merge, the node that remains. The comments on the target move to
    /// it in the same transaction, edge fields and replies intact, instead of being deleted;
    /// the comments on the target's descendants are deleted with them as always.
    ///
    /// Returns the outcome, or `Ok(Err(VersionConflict))` when the target's persisted version
    /// is not `expected_version` — nothing is deleted in that case.
    pub async fn delete_subtree_atomic(
        &self,
        node_id: &str,
        expected_version: i64,
        subtree_ids: &[String],
        comments_to: Option<&str>,
        source: Option<String>,
        write_context: WriteContext,
    ) -> Result<std::result::Result<SubtreeDeleteOutcome, VersionConflict>> {
        let target = match self.get_node(node_id).await? {
            Some(n) => n,
            None => return Ok(Ok(SubtreeDeleteOutcome::NotFound)),
        };

        // A schema is always a root (its `must_be_root` structural rule refuses
        // any `has_child` edge onto one), so only the target can be a schema. The
        // scan over the whole subtree is defensive: should one ever be nested,
        // deleting its container must not cascade it away unchecked.
        for schema in self.schema_nodes_among(subtree_ids).await? {
            self.assert_schema_deletable(&schema).await?;
        }

        // OCC check on target before entering the transaction.
        if target.version != expected_version {
            return Ok(Err(VersionConflict {
                node_id: node_id.to_string(),
                expected: expected_version,
                actual: target.version,
            }));
        }

        // Single-transaction delete — FK CASCADE cleans relationship and embedding rows.
        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin subtree delete transaction")?;

        // Re-check target version inside the transaction to close the TOCTOU window.
        let check_sql = "SELECT version FROM node WHERE id = ?1";
        let mut check_rows = tx
            .query(check_sql, libsql::params![node_id.to_string()])
            .await
            .context("Failed to re-check target version")?;
        let actual_version: i64 = match check_rows.next().await? {
            Some(row) => row.get(0)?,
            None => {
                // Node disappeared between pre-check and transaction — idempotent.
                return Ok(Ok(SubtreeDeleteOutcome::NotFound));
            }
        };
        drop(check_rows);
        if actual_version != expected_version {
            // Dropping `tx` uncommitted rolls it back; nothing was written yet.
            return Ok(Err(VersionConflict {
                node_id: node_id.to_string(),
                expected: expected_version,
                actual: actual_version,
            }));
        }

        // The subtree as of this write must be the one the caller collected.
        let walked: HashSet<String> = delete_set(&tx, node_id)
            .await
            .context("Failed to re-walk the subtree to delete")?
            .into_iter()
            .collect();
        let collected: HashSet<&str> = subtree_ids.iter().map(String::as_str).collect();
        if walked.len() != collected.len()
            || !walked.iter().all(|id| collected.contains(id.as_str()))
        {
            return Ok(Ok(SubtreeDeleteOutcome::SubtreeChanged));
        }

        // A merge keeps the target's own comments: they move to the node that
        // remains, with their edge fields, and leave the set deleted.
        let mut all_ids: Vec<String> = subtree_ids.to_vec();
        if let Some(survivor_id) = comments_to {
            // Checked again here: a comment added since the caller's check
            // must not land on a node that takes none.
            if let Some(refusal) = comment_move_refusal(&tx, node_id, survivor_id).await? {
                // Dropping `tx` uncommitted rolls it back; nothing was written yet.
                return Ok(Ok(SubtreeDeleteOutcome::CommentsCannotMove(refusal)));
            }
            let kept: HashSet<String> = comment_threads_of(&tx, &[node_id.to_string()])
                .await?
                .into_iter()
                .collect();
            tx.execute(
                &format!(
                    "UPDATE relationship SET out_node = ?2, modified_at = ?3, \
                     version = version + 1 \
                     WHERE out_node = ?1 AND relationship_type = ?4 \
                     AND in_node IN (SELECT id FROM node WHERE {})",
                    crate::db::schema::is_a_sql(
                        "node_type",
                        &[crate::models::CoreNodeType::Comment]
                    )
                ),
                libsql::params![
                    node_id.to_string(),
                    survivor_id.to_string(),
                    Utc::now().to_rfc3339(),
                    crate::models::COMMENT_ON
                ],
            )
            .await
            .context("Failed to move the comments of a merged node")?;
            all_ids.retain(|id| !kept.contains(id));
        }

        // Read in the transaction, so the rows reported as deleted are the
        // rows the delete removes. Every chunk runs against the same `tx`, so
        // a failure partway through rolls back the whole delete rather than
        // leaving the subtree half-deleted.
        let nodes_to_delete = nodes_parent_first_on(&tx, &all_ids)
            .await
            .context("Failed to fetch subtree nodes for deletion")?;
        delete_ids_on(&tx, &all_ids)
            .await
            .context("Failed to delete subtree nodes")?;

        tx.commit()
            .await
            .context("Failed to commit subtree delete transaction")?;
        drop(db);

        // Emit one NodeDeleted notification per deleted node after commit.
        for node in &nodes_to_delete {
            self.notify(StoreChange {
                operation: StoreOperation::Deleted,
                node: node.clone(),
                source: source.clone(),
                previous_node: None,
                playbook_context: None,
                write_context,
            });
        }

        Ok(Ok(SubtreeDeleteOutcome::Deleted(nodes_to_delete)))
    }

    /// Delete exactly one node, and only if it has no `has_child` children.
    ///
    /// The non-cascading counterpart of [`Self::delete_subtree_atomic`]. The node's own
    /// relationship and embedding rows go with it (FK CASCADE), and so do the comments on it
    /// with their replies; no other node is touched. The children check runs inside the write transaction, after the writer lock is taken,
    /// so a child attached after the caller collected its subtree is reported as
    /// [`LeafDeleteOutcome::HasChildren`] instead of being orphaned.
    ///
    /// **OCC:** the node is version-checked at `expected_version` inside the transaction;
    /// a mismatch is `Ok(Err(VersionConflict))` and nothing is written. The version check
    /// precedes the children check.
    ///
    /// **Events:** one `NodeDeleted` notification per deleted node (the node, its comments and
    /// their replies) after commit, only when the node was deleted, the node first and each
    /// reply after its comment.
    pub async fn delete_leaf_atomic(
        &self,
        node_id: &str,
        expected_version: i64,
        source: Option<String>,
        write_context: WriteContext,
    ) -> Result<std::result::Result<LeafDeleteOutcome, VersionConflict>> {
        let node = match self.get_node(node_id).await? {
            Some(n) => n,
            None => return Ok(Ok(LeafDeleteOutcome::NotFound)),
        };
        self.assert_schema_deletable(&node).await?;
        if node.version != expected_version {
            return Ok(Err(VersionConflict {
                node_id: node_id.to_string(),
                expected: expected_version,
                actual: node.version,
            }));
        }

        // The authoritative checks run inside the write transaction: the writer lock
        // serializes against any concurrent child insert.
        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin leaf delete transaction")?;
        // Authoritative re-check under the writer lock. The pre-reads above run before the
        // lock, so a writer that bumps the version or attaches a child between them and this
        // transaction is only visible here. It cannot be hit deterministically from a test
        // (the pre-check returns first for any stale version supplied up front); it stays to
        // guard exactly that window.
        let mut recheck = tx
            .query(
                "SELECT version, \
                 (SELECT COUNT(*) FROM relationship \
                  WHERE in_node = ?1 AND relationship_type = 'has_child') \
                 FROM node WHERE id = ?1",
                libsql::params![node_id.to_string()],
            )
            .await
            .context("Failed to re-check leaf delete target")?;
        let (actual_version, now_children): (i64, i64) = match recheck.next().await? {
            Some(row) => (row.get(0)?, row.get(1)?),
            None => return Ok(Ok(LeafDeleteOutcome::NotFound)),
        };
        drop(recheck);
        if actual_version != expected_version {
            return Ok(Err(VersionConflict {
                node_id: node_id.to_string(),
                expected: expected_version,
                actual: actual_version,
            }));
        }
        if now_children > 0 {
            return Ok(Ok(LeafDeleteOutcome::HasChildren {
                child_count: now_children as u64,
            }));
        }

        // The comments on the node and their replies go with it.
        let mut ids = vec![node_id.to_string()];
        ids.extend(comment_threads_of(&tx, &ids).await?);
        let deleted = nodes_parent_first_on(&tx, &ids).await?;
        delete_ids_on(&tx, &ids)
            .await
            .context("Failed to delete leaf node")?;
        tx.commit()
            .await
            .context("Failed to commit leaf delete transaction")?;
        drop(db);

        for node in deleted {
            self.notify(StoreChange {
                operation: StoreOperation::Deleted,
                node,
                source: source.clone(),
                previous_node: None,
                playbook_context: None,
                write_context,
            });
        }

        Ok(Ok(LeafDeleteOutcome::Deleted))
    }

    /// Delete all descendants of `parent_id` (the full child subtree) without touching the parent,
    /// against the caller's `tx` (ADR-069 §1a/S3, closing F4).
    ///
    /// Collects every descendant id with the comments on them and their replies, then deletes
    /// them. FK CASCADE cleans relationship and embedding rows automatically. No OCC check.
    /// Running inside the caller's `tx` is what lets `replace_description_subtree` compose the
    /// delete and the recreate that follows into one transaction, so a failure recreating the
    /// subtree rolls back the delete instead of leaving the schema's description gone with
    /// nothing replacing it.
    /// Bypasses `assert_schema_deletable`: a `has_child` descendant is never a
    /// schema (a schema is always a root).
    pub(crate) async fn delete_children_subtree_unchecked_in_tx(
        tx: &Tx<'_>,
        parent_id: &str,
    ) -> Result<()> {
        let conn = tx.conn();
        let mut rows = conn
            .query(
                SUBTREE_DESCENDANTS_SQL,
                libsql::params![parent_id.to_string()],
            )
            .await
            .context("Failed to collect the children subtree")?;
        let mut ids: Vec<String> = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get(0)?);
        }
        drop(rows);
        // The comments on the subtree and their replies go with it.
        let threads = comment_threads_of(conn, &ids).await?;
        ids.extend(threads);
        delete_ids_on(conn, &ids)
            .await
            .context("Failed to delete children subtree")?;
        Ok(())
    }

    /// Delete exactly the given node ids (and, via FK CASCADE, their
    /// relationship/embedding rows). No OCC check — for internal system
    /// operations. No production code calls it today; it exists as a
    /// store-level primitive for pruning a known set of ids, and tests use it
    /// to put a database into a pre-seed state (including by deleting a core
    /// schema node, which the guarded deletes refuse).
    ///
    /// Bypasses `assert_schema_deletable`, so the caller owns the check that
    /// the ids are not schema nodes. Do not route schema-node ids through this
    /// outside such a test — the FK CASCADE would silently destroy their
    /// relationship declarations.
    pub async fn delete_nodes_by_ids_unchecked(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        // Chunk under SQLite's compiled SQLITE_MAX_VARIABLE_NUMBER (32766).
        const ID_CHUNK: usize = 900;
        // One guard across all chunks so a multi-chunk delete is not interleaved
        // with another writer halfway through.
        let db = self.write().await;
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            // The remote-tool approval of each node goes with it, under the
            // guard and before the delete (a schema takes every record of
            // the database with it).
            let mut rows = db
                .query(
                    &format!(
                        "SELECT id, node_type FROM node WHERE id IN ({})",
                        placeholders.join(", ")
                    ),
                    params.clone(),
                )
                .await
                .context("Failed to read nodes to delete")?;
            while let Some(row) = rows.next().await? {
                self.end_tool_approval(&row.get::<String>(0)?, None, &row.get::<String>(1)?);
            }
            drop(rows);
            let sql = format!("DELETE FROM node WHERE id IN ({})", placeholders.join(", "));
            db.execute(&sql, params)
                .await
                .context("Failed to delete nodes by id")?;
        }
        Ok(())
    }

    /// Remove top-level `keys` from a node's properties JSON, on the caller's
    /// transaction. [`Self::update_node_in_tx`] only adds and replaces keys,
    /// so a write that clears one removes it here.
    pub(crate) async fn remove_property_keys_in_tx(
        tx: &Tx<'_>,
        node_id: &str,
        keys: &[&str],
    ) -> Result<()> {
        for key in keys {
            tx.conn()
                .execute(
                    "UPDATE node SET properties = json_remove(properties, ?1) WHERE id = ?2",
                    libsql::params![format!("$.{key}"), node_id.to_string()],
                )
                .await
                .context("Failed to remove property key")?;
        }
        Ok(())
    }

    /// Set a boolean value at a JSON path within a node's properties in-place
    /// using `json_set`. `json_path` must start with `$.` (e.g. `$._seed.user_modified`).
    ///
    /// Best-effort and OCC-bypassing: no version check, no version bump. Used
    /// to stamp bookkeeping metadata (e.g. `_seed.user_modified`) alongside a
    /// caller's own version-checked update without racing it or requiring the
    /// caller to round-trip the flag through its own `NodeUpdate`. Only safe
    /// for values where a lost or doubled write is harmless — e.g. an
    /// idempotent boolean flag, where setting it to the same value twice has
    /// no observable effect beyond an undercounted `version`. Do not use for
    /// values a concurrent writer could legitimately race to change.
    pub async fn set_property_bool(
        &self,
        node_id: &str,
        json_path: &str,
        value: bool,
    ) -> Result<()> {
        // json_set's value argument must be JSON, not SQLite's 0/1 integer
        // affinity, or the stored value round-trips as an int instead of a bool.
        let json_value = if value { "true" } else { "false" };
        self.write()
            .await
            .execute(
                "UPDATE node SET properties = json_set(properties, ?1, json(?2)) WHERE id = ?3",
                libsql::params![json_path.to_string(), json_value, node_id.to_string()],
            )
            .await
            .context("Failed to set property key")?;
        Ok(())
    }

    /// Set a string value at a JSON path within a node's properties in-place.
    /// Same best-effort, OCC-bypassing posture as [`Self::set_property_bool`]
    /// — see its doc comment for when this is (and isn't) safe to use.
    ///
    /// Unlike the bool variant, `json_set` is passed the raw string directly
    /// (not wrapped in `json(...)`), since `json()` would parse the string as
    /// JSON syntax rather than storing it as a JSON string value — a
    /// content-hash string like a hex digest happens not to be valid JSON on
    /// its own, but relying on that would be fragile.
    pub async fn set_property_string(
        &self,
        node_id: &str,
        json_path: &str,
        value: &str,
    ) -> Result<()> {
        self.write()
            .await
            .execute(
                "UPDATE node SET properties = json_set(properties, ?1, ?2) WHERE id = ?3",
                libsql::params![
                    json_path.to_string(),
                    value.to_string(),
                    node_id.to_string()
                ],
            )
            .await
            .context("Failed to set property key")?;
        Ok(())
    }

    /// Set several string values at JSON paths within a node's properties in
    /// one statement, so a reader sees all of them or none. Same
    /// OCC-bypassing posture as [`Self::set_property_bool`]: no version
    /// check, no version bump.
    ///
    /// For system-owned fields no client writes, where the write must not
    /// collide with a user's version-checked edit of the same node.
    pub async fn set_property_strings(
        &self,
        node_id: &str,
        values: &[(String, String)],
    ) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let mut params: Vec<libsql::Value> = Vec::with_capacity(values.len() * 2 + 1);
        let mut placeholders = Vec::with_capacity(values.len());
        for (json_path, value) in values {
            params.push(json_path.clone().into());
            params.push(value.clone().into());
            placeholders.push(format!("?{}, ?{}", params.len() - 1, params.len()));
        }
        params.push(node_id.to_string().into());
        let sql = format!(
            "UPDATE node SET properties = json_set(properties, {}) WHERE id = ?{}",
            placeholders.join(", "),
            params.len()
        );
        self.write()
            .await
            .execute(&sql, params)
            .await
            .context("Failed to set property keys")?;
        Ok(())
    }

    /// Delete `id` only if its persisted version is `expected_version`, and
    /// return 1 when it deleted the node, or 0 when the node is missing or at
    /// another version; the comments deleted with it are not counted. The node's relationship and embedding rows go with it (FK
    /// CASCADE), and so do the comments on it with their replies.
    ///
    /// The reads before the write guard only fail fast. The version that
    /// decides is read under the guard, in the delete's transaction, so an
    /// edit that commits while this call waits for the guard is never
    /// deleted. A `NodeDeleted` notification follows for each node deleted,
    /// carrying the row read under the guard, the node first and each reply
    /// after its comment.
    pub async fn delete_with_version_check(
        &self,
        id: &str,
        expected_version: i64,
        source: Option<String>,
        write_context: WriteContext,
    ) -> Result<usize> {
        let node = match self.get_node(id).await? {
            Some(n) => n,
            None => return Ok(0),
        };
        if node.version != expected_version {
            return Ok(0);
        }
        self.assert_schema_deletable(&node).await?;

        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin versioned delete transaction")?;
        let mut rows = tx
            .query(
                "SELECT * FROM node WHERE id = ?1 AND version = ?2",
                libsql::params![id.to_string(), expected_version],
            )
            .await
            .context("Failed to re-read node before a versioned delete")?;
        if rows.next().await?.is_none() {
            return Ok(0);
        }
        drop(rows);
        // The comments on the node and their replies go with it.
        let threads = comment_threads_of(&tx, &[id.to_string()]).await?;
        let mut ids = vec![id.to_string()];
        ids.extend(threads.iter().cloned());
        let deleted = nodes_parent_first_on(&tx, &ids).await?;
        delete_ids_on(&tx, &threads).await?;
        tx.execute(
            "DELETE FROM node WHERE id = ?1 AND version = ?2",
            libsql::params![id.to_string(), expected_version],
        )
        .await
        .context("Failed to delete node with version check")?;
        tx.commit()
            .await
            .context("Failed to commit versioned delete transaction")?;
        drop(db);

        for node in deleted {
            self.notify(StoreChange {
                operation: StoreOperation::Deleted,
                node,
                source: source.clone(),
                previous_node: None,
                playbook_context: None,
                write_context,
            });
        }
        Ok(1)
    }

    pub async fn query_nodes(&self, query: NodeQuery) -> Result<Vec<Node>> {
        self.query_nodes_excluding(query, &[]).await
    }

    /// [`Self::query_nodes`], leaving out every node whose type is one of
    /// `excluded` or extends one of them.
    ///
    /// The exclusion is a condition of each statement this runs, the title
    /// stem fallback included, so it applies before `limit` and a page is
    /// never short because excluded rows filled it.
    pub async fn query_nodes_excluding(
        &self,
        query: NodeQuery,
        excluded: &[crate::models::CoreNodeType],
    ) -> Result<Vec<Node>> {
        self.query_nodes_where(query, excluded, Vec::new()).await
    }

    /// [`Self::query_nodes`] as a listing in the `Knowledge` search scope:
    /// the rows `listing` leaves out are left out by the statement, ahead of
    /// `limit`, so a page holds `limit` rows whenever that many belong.
    ///
    /// For a query with no `mentioned_by`, which is its own statement and
    /// takes no scope.
    pub async fn list_knowledge_nodes(
        &self,
        query: NodeQuery,
        listing: KnowledgeListing,
    ) -> Result<Vec<Node>> {
        self.query_nodes_where(query, &[], knowledge_listing_conditions("node", listing))
            .await
    }

    /// [`Self::query_nodes_excluding`] with `extra` conditions on the `node`
    /// row, each ANDed into every statement but the `mentioned_by` one.
    async fn query_nodes_where(
        &self,
        query: NodeQuery,
        excluded: &[crate::models::CoreNodeType],
        extra: Vec<String>,
    ) -> Result<Vec<Node>> {
        if let Some(ref mentioned_node_id) = query.mentioned_by {
            let sql = format!(
                "SELECT n.* FROM node n JOIN relationship r ON r.in_node = n.id WHERE r.out_node = ?1 AND r.relationship_type = 'mentions'{}{}",
                Self::and_default_query_conditions("n", query.include_archived),
                Self::and_excluded_types("n.node_type", excluded)
            );
            let mut rows = self
                .read()
                .await?
                .query(&sql, libsql::params![mentioned_node_id.clone()])
                .await
                .context("Failed to query mentioned_by nodes")?;
            let mut nodes = Vec::new();
            while let Some(row) = rows.next().await? {
                nodes.push(Self::row_to_node(&row)?);
            }
            return Ok(nodes);
        }

        // Collect every scalar condition (content/title/type) into one shared
        // AND-chain so `content_contains` composes with `node_type`,
        // `title_contains`, and (below) `ids` instead of one filter silently
        // dropping the others. Shared with `count_nodes` via
        // `build_scalar_conditions` so a filter added here composes the same
        // way in both.
        let subtypes = self
            .resolve_query_subtypes(query.node_type.as_deref())
            .await?;
        let (mut conditions, bind_values) =
            Self::build_scalar_conditions_with_subtypes(&query, subtypes.as_deref());
        conditions.extend(crate::governance::excluded_types_sql("node_type", excluded));
        conditions.extend(extra.iter().cloned());

        // id-scoping (e.g. a collection's members). Build `id IN (…)` and
        // CHUNK it under SQLite's bound-parameter ceiling so a large member set
        // can't overflow the limit. Each chunk also carries the
        // content/title/node_type conditions already collected, so this path
        // stays scoped the same way the unchunked path below is. `limit`/
        // `offset` are intentionally NOT applied per-chunk — the caller
        // (`ops::query_nodes`) paginates the merged, id-scoped set in memory.
        // Per-chunk row order is not globally meaningful (chunk boundaries are
        // arbitrary), so `order_by`, when present, is applied once via an
        // in-memory sort over the FULL merged set below rather than per chunk.
        // Empty id set ⇒ no rows can match.
        if let Some(ref ids) = query.ids {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            const ID_CHUNK: usize = 900;
            let mut nodes = Vec::new();
            for chunk in ids.chunks(ID_CHUNK) {
                let mut conds = conditions.clone();
                let mut binds = bind_values.clone();
                let start = binds.len();
                let placeholders: Vec<String> = chunk
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!("?{}", start + i + 1))
                    .collect();
                conds.push(format!("id IN ({})", placeholders.join(", ")));
                for id in chunk {
                    binds.push(libsql::Value::Text(id.clone()));
                }
                let sql = format!("SELECT * FROM node WHERE {}", conds.join(" AND "));
                let chunk_nodes = self
                    .query_nodes_from_sql(&sql, binds)
                    .await
                    .context("Failed to query nodes by id set")?;
                nodes.extend(chunk_nodes);
            }
            if let Some(ref order_by) = query.order_by {
                Self::sort_nodes_by(&mut nodes, order_by);
            }
            return Ok(nodes);
        }

        let where_clause = if !conditions.is_empty() {
            format!("WHERE {}", conditions.join(" AND "))
        } else {
            String::new()
        };

        // ORDER BY must run before LIMIT/OFFSET are applied — SQLite makes no
        // ordering guarantee for a plain table scan, so without this the
        // LIMIT/OFFSET below would slice an arbitrary (effectively
        // insertion-order) subset instead of the documented order, and
        // repeated calls with the same query could return different rows or
        // the same rows in a different order.
        let order_by_clause = match query.order_by.as_ref() {
            Some(order_by) => format!(" ORDER BY {}", Self::order_by_sql(order_by)),
            None => String::new(),
        };

        let limit_offset = match (query.limit, query.offset) {
            (None, None) => String::new(),
            (Some(l), None) => format!(" LIMIT {}", l),
            (None, Some(o)) => format!(" LIMIT -1 OFFSET {}", o),
            (Some(l), Some(o)) => format!(" LIMIT {} OFFSET {}", l, o),
        };

        let sql = format!(
            "SELECT * FROM node {}{}{}",
            where_clause, order_by_clause, limit_offset
        );
        let nodes = self
            .query_nodes_from_sql(&sql, bind_values)
            .await
            .context("Failed to query nodes")?;

        // Exact-substring title match found nothing: fall back to a
        // stem-token match so a word variant of a title (e.g. "groceries"
        // query vs a "...grocery store" title) still resolves. Plain
        // substring-of-title matching per token can't handle this case at all
        // ("groceries" is not a substring of "grocery store" in either
        // direction), so the fallback compares tokenized query words against
        // tokenized title words by shared stem instead. Only engaged on a
        // genuine miss so the precise exact-substring match (and its
        // ordering) stays authoritative whenever it finds anything. Skipped
        // when `content_contains` is also set — the fallback has no notion of
        // content matching, so running it would silently drop that condition.
        if nodes.is_empty() && query.content_contains.is_none() {
            if let Some(ref search_q) = query.title_contains {
                // Below `TITLE_STEM_FALLBACK_MIN_QUERY_LEN`, skip the fallback
                // entirely rather than bounding-and-running it — see that
                // constant's doc comment. Falls through to the empty `nodes`
                // already established by the exact-substring miss above.
                if search_q.trim().chars().count() >= TITLE_STEM_FALLBACK_MIN_QUERY_LEN {
                    return self
                        .query_nodes_title_stem_fallback(
                            search_q,
                            query.node_type.as_deref(),
                            query.include_archived,
                            (excluded, &extra),
                            query.limit,
                            query.offset,
                        )
                        .await;
                }
            }
        }
        Ok(nodes)
    }

    /// Build the shared AND-chain of scalar conditions (content/title/type)
    /// used by both `query_nodes` and `count_nodes`, so a filter added to one
    /// automatically composes the same way in the other. Deliberately
    /// excludes `id`/`ids`/`mentioned_by`, which have their own dedicated
    /// handling (early-return / id-chunking / join) in both callers. Returns
    /// the SQL condition fragments plus their positional bind values,
    /// numbered from `?1`.
    /// Resolve a queried type's descendant closure, for `node_type` expansion.
    ///
    /// Returns `None` when there is nothing to expand — no type filter, the
    /// `*` wildcard, or a database in which nothing declares `extends` — so
    /// the overwhelmingly common case costs one cheap existence check rather
    /// than a recursive walk, and compiles to exactly the SQL it did before.
    async fn resolve_query_subtypes(&self, node_type: Option<&str>) -> Result<Option<Vec<String>>> {
        let Some(nt) = node_type else {
            return Ok(None);
        };
        if nt == "*" {
            return Ok(None);
        }

        // Cheap guard: `extends` edges are rare, and absent entirely until
        // something declares one. Checking for any at all is a single indexed
        // lookup, versus a recursive CTE per query.
        if !self.has_any_extends_edge().await? {
            return Ok(None);
        }

        Ok(Some(self.get_subtype_closure(nt).await?))
    }

    /// `build_scalar_conditions`, with the `node_type` filter expanded to a
    /// resolved subtype set (ADR-078).
    ///
    /// `subtypes` is the queried type's full descendant closure — `task` plus
    /// every schema transitively extending it — compiling `node_type = ?` into
    /// `node_type IN (…)` so a query for a base type matches its subtypes'
    /// instances too. `None` keeps the single-type equality, which is the
    /// pre-`extends` behavior and what every unextended type resolves to.
    ///
    /// The closure cannot be resolved here: this is an associated function
    /// with no `self` and no connection, and it is synchronous. Both callers
    /// (`query_nodes`, `count_nodes`) are `async fn` on `&self` and resolve it
    /// before calling in. Expanding at this one point still makes every caller
    /// constructing a `NodeQuery` subtype-aware without touching any of them.
    fn build_scalar_conditions_with_subtypes(
        query: &NodeQuery,
        subtypes: Option<&[String]>,
    ) -> (Vec<String>, Vec<libsql::Value>) {
        let mut conditions = Vec::new();
        let mut bind_values: Vec<libsql::Value> = Vec::new();

        if let Some(ref search_q) = query.content_contains {
            let search_lower = Self::like_contains_pattern(search_q);
            conditions.push(format!(
                "LOWER(content) LIKE ?{} ESCAPE '\\'",
                bind_values.len() + 1
            ));
            bind_values.push(libsql::Value::Text(search_lower));
        }

        if let Some(ref search_q) = query.title_contains {
            let search_lower = Self::like_contains_pattern(search_q);
            conditions.push(format!(
                "title IS NOT NULL AND LOWER(title) LIKE ?{} ESCAPE '\\'",
                bind_values.len() + 1
            ));
            bind_values.push(libsql::Value::Text(search_lower));
        }

        // "*" is the codebase-wide wildcard convention for "all types" (see
        // `ExecuteQueryInput::target_type` and `QueryService::build_query`'s
        // identical `!= "*"` guard) — filtering for the *literal* node_type
        // '*' would never match a real row (no stored type name can be '*';
        // `QueryDefinition::validate_identifiers` reserves it), so a
        // caller-supplied wildcard must skip the condition entirely rather
        // than add one that can only ever produce zero rows.
        if let Some(ref nt) = query.node_type {
            if nt != "*" {
                match subtypes {
                    // A resolved closure always contains at least the queried
                    // type itself, so a 1-element set is the unextended case
                    // and compiles to the same equality as before.
                    Some(types) if types.len() > 1 => {
                        let placeholders: Vec<String> = types
                            .iter()
                            .enumerate()
                            .map(|(i, _)| format!("?{}", bind_values.len() + 1 + i))
                            .collect();
                        conditions.push(format!("node_type IN ({})", placeholders.join(", ")));
                        for t in types {
                            bind_values.push(libsql::Value::Text(t.clone()));
                        }
                    }
                    _ => {
                        conditions.push(format!("node_type = ?{}", bind_values.len() + 1));
                        bind_values.push(libsql::Value::Text(nt.clone()));
                    }
                }
            }
        }

        // An archived node participates in no query, count or list, and a
        // type the registry leaves out of default queries is left out here
        // (ADR-087 §2). Both rules are the governance module's.
        conditions.extend(crate::governance::default_query_conditions(
            "",
            query.include_archived,
        ));

        (conditions, bind_values)
    }

    /// The participation condition alone, as an ` AND ...` suffix: for a list
    /// that leaves archived nodes out but shows a type default queries do
    /// not. Backlinks are the case: a chat message that mentions a node is
    /// listed, and leads to its chat (ADR-088 §3).
    pub(super) fn and_participates(alias: &str) -> String {
        format!(" AND {}", crate::governance::participates_sql(alias))
    }

    /// The condition leaving out `excluded` and every type extending one of
    /// them, as an ` AND ...` suffix. Empty when nothing is excluded.
    fn and_excluded_types(type_column: &str, excluded: &[crate::models::CoreNodeType]) -> String {
        crate::governance::excluded_types_sql(type_column, excluded)
            .map(|condition| format!(" AND {condition}"))
            .unwrap_or_default()
    }

    /// The governance conditions for a default query over the `node` table
    /// aliased `alias`, as an ` AND ...` suffix for a statement that already
    /// has a WHERE clause. Empty when there is nothing to add.
    pub(super) fn and_default_query_conditions(alias: &str, include_archived: bool) -> String {
        crate::governance::default_query_conditions(alias, include_archived)
            .into_iter()
            .map(|condition| format!(" AND {condition}"))
            .collect()
    }

    /// Build a lowercased `%term%` LIKE pattern in which every character of
    /// `term` matches literally.
    ///
    /// `%` and `_` are LIKE wildcards, so a search term containing either
    /// silently changes the query's meaning: a bare `%` matches every row, and
    /// `user_id` matches `userXid`. Both are ordinary characters someone may
    /// search for (`50%`, `snake_case`), so they are escaped here and the
    /// caller pairs this with an `ESCAPE '\'` clause. The escape character
    /// itself is escaped first, or a term containing a backslash would consume
    /// the escape of whatever followed it.
    ///
    /// Unlike `QueryService::escape_string_for_like`, this does not escape
    /// single quotes: the result is passed as a bound parameter rather than
    /// interpolated into SQL, so quote handling is the driver's job.
    pub(super) fn like_contains_pattern(term: &str) -> String {
        let escaped = term
            .to_ascii_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        format!("%{}%", escaped)
    }

    /// Count nodes matching `query` without materializing full records — the
    /// counting counterpart to `query_nodes` for callers (e.g. `nodespace
    /// diagnostics`) that only need a total, not the rows themselves. A
    /// `SELECT COUNT(*)` over a table too large to page through in full is
    /// still O(1) in response size, unlike listing every row up to some
    /// generous limit purely to call `.len()` on the result.
    ///
    /// Mirrors `query_nodes`'s priority order (`mentioned_by` > `ids` >
    /// scalar conditions) and the same AND-chain composition via
    /// `build_scalar_conditions`, but issues `SELECT COUNT(*)` instead of
    /// `SELECT *` and ignores `order_by`/`limit`/`offset` — meaningless for a
    /// scalar count. Does NOT handle `query.id` (exact id lookup); that
    /// priority tier is handled by `NodeService::count_nodes` via
    /// `get_node`, mirroring how `query_nodes_simple` handles it above the
    /// store layer.
    ///
    /// Does NOT replicate `query_nodes`'s title-stem fallback: a
    /// `title_contains` value with zero exact-substring matches counts as
    /// zero here even though `query_nodes` would then retry with stem
    /// matching. No current caller sets `title_contains` when counting; if
    /// one starts to, this is the place to add the same fallback.
    pub async fn count_nodes(&self, query: &NodeQuery) -> Result<i64> {
        if let Some(ref mentioned_node_id) = query.mentioned_by {
            let sql = format!(
                "SELECT COUNT(*) FROM node n JOIN relationship r ON r.in_node = n.id WHERE r.out_node = ?1 AND r.relationship_type = 'mentions'{}",
                Self::and_default_query_conditions("n", query.include_archived)
            );
            return self
                .count_from_sql(&sql, libsql::params![mentioned_node_id.clone()])
                .await
                .context("Failed to count mentioned_by nodes");
        }

        let subtypes = self
            .resolve_query_subtypes(query.node_type.as_deref())
            .await?;
        let (conditions, bind_values) =
            Self::build_scalar_conditions_with_subtypes(query, subtypes.as_deref());

        // Same id-chunking as `query_nodes` (SQLite's bound-parameter
        // ceiling), summing the per-chunk counts. Chunks are disjoint slices
        // of `ids`, so this only double-counts a row if `ids` itself
        // contains a duplicate id — matching `query_nodes`'s existing
        // (also non-deduplicating) behavior for the same input.
        if let Some(ref ids) = query.ids {
            if ids.is_empty() {
                return Ok(0);
            }
            const ID_CHUNK: usize = 900;
            let mut total: i64 = 0;
            for chunk in ids.chunks(ID_CHUNK) {
                let mut conds = conditions.clone();
                let mut binds = bind_values.clone();
                let start = binds.len();
                let placeholders: Vec<String> = chunk
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!("?{}", start + i + 1))
                    .collect();
                conds.push(format!("id IN ({})", placeholders.join(", ")));
                for id in chunk {
                    binds.push(libsql::Value::Text(id.clone()));
                }
                let sql = format!("SELECT COUNT(*) FROM node WHERE {}", conds.join(" AND "));
                total += self
                    .count_from_sql(&sql, binds)
                    .await
                    .context("Failed to count nodes by id set")?;
            }
            return Ok(total);
        }

        let where_clause = if !conditions.is_empty() {
            format!("WHERE {}", conditions.join(" AND "))
        } else {
            String::new()
        };
        let sql = format!("SELECT COUNT(*) FROM node {}", where_clause);
        self.count_from_sql(&sql, bind_values)
            .await
            .context("Failed to count nodes")
    }

    /// Count root nodes (nodes with no parent edge) without listing them —
    /// the counting counterpart to `get_roots`. Mirrors `get_roots`'s
    /// `WHERE` clause exactly, so the two never disagree on which rows
    /// qualify.
    pub async fn count_roots(&self, include_archived: bool) -> Result<i64> {
        let sql = format!(
            "SELECT COUNT(*) FROM node WHERE id NOT IN (SELECT out_node FROM relationship WHERE relationship_type = 'has_child'){}",
            Self::and_default_query_conditions("", include_archived)
        );
        self.count_from_sql(&sql, ())
            .await
            .context("Failed to count roots")
    }

    /// Map an `OrderBy` value to a SQL `ORDER BY` fragment (column list only,
    /// no `ORDER BY` keyword). `id ASC` is always appended as a deterministic
    /// tiebreaker so two nodes that share the same primary sort value (e.g.
    /// identical `created_at` timestamps) still sort the same way on every
    /// call — without it, SQLite's tie order is unspecified and pagination
    /// across repeated calls could reorder or duplicate/skip rows at the
    /// boundary.
    fn order_by_sql(order_by: &OrderBy) -> &'static str {
        match order_by {
            OrderBy::CreatedAsc => "created_at ASC, id ASC",
            OrderBy::CreatedDesc => "created_at DESC, id ASC",
            OrderBy::ModifiedAsc => "modified_at ASC, id ASC",
            OrderBy::ModifiedDesc => "modified_at DESC, id ASC",
            OrderBy::ContentAsc => "LOWER(content) ASC, id ASC",
            OrderBy::ContentDesc => "LOWER(content) DESC, id ASC",
            OrderBy::NodeTypeAsc => "node_type ASC, id ASC",
            OrderBy::NodeTypeDesc => "node_type DESC, id ASC",
        }
    }

    /// In-memory equivalent of [`Self::order_by_sql`], used where results are
    /// merged from multiple SQL queries (the id-chunked path) and a single
    /// SQL `ORDER BY` can't cover the whole result set. Mirrors the same
    /// column choice and `id` tiebreaker so behavior matches the SQL path.
    fn sort_nodes_by(nodes: &mut [Node], order_by: &OrderBy) {
        match order_by {
            OrderBy::CreatedAsc => nodes.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.id.cmp(&b.id))
            }),
            OrderBy::CreatedDesc => nodes.sort_by(|a, b| {
                b.created_at
                    .cmp(&a.created_at)
                    .then_with(|| a.id.cmp(&b.id))
            }),
            OrderBy::ModifiedAsc => nodes.sort_by(|a, b| {
                a.modified_at
                    .cmp(&b.modified_at)
                    .then_with(|| a.id.cmp(&b.id))
            }),
            OrderBy::ModifiedDesc => nodes.sort_by(|a, b| {
                b.modified_at
                    .cmp(&a.modified_at)
                    .then_with(|| a.id.cmp(&b.id))
            }),
            OrderBy::ContentAsc => nodes.sort_by(|a, b| {
                a.content
                    .to_ascii_lowercase()
                    .cmp(&b.content.to_ascii_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            }),
            OrderBy::ContentDesc => nodes.sort_by(|a, b| {
                b.content
                    .to_ascii_lowercase()
                    .cmp(&a.content.to_ascii_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            }),
            OrderBy::NodeTypeAsc => {
                nodes.sort_by(|a, b| a.node_type.cmp(&b.node_type).then_with(|| a.id.cmp(&b.id)))
            }
            OrderBy::NodeTypeDesc => {
                nodes.sort_by(|a, b| b.node_type.cmp(&a.node_type).then_with(|| a.id.cmp(&b.id)))
            }
        }
    }

    /// Stem-token fallback for `title_contains` when the exact-substring
    /// match returns zero rows. Reuses the same tokenization/stop-word rules
    /// `bm25_search_titles` applies for FTS queries, but compares word-to-word
    /// by shared stem rather than via FTS5 (whose `unicode61` tokenizer does
    /// no stemming) or via substring-of-whole-title (which can't match a word
    /// variant like "groceries" against "grocery store").
    ///
    /// Candidates are narrowed by `node_type` in SQL (cheap, exact), then the
    /// stem comparison runs in Rust over that set — SQL has no clean way to
    /// express "any word in title shares a stem with any query token".
    ///
    /// Matches are OR'd across query tokens (any shared stem qualifies), so a
    /// multi-word query is a broader net than the exact-substring path's
    /// implicit AND. Results are ranked by how many distinct query tokens
    /// matched before `limit`/`offset` apply, so a `limit`-truncated result
    /// keeps the closest matches rather than an arbitrary OR-qualifying set.
    ///
    /// The candidate SQL scan is capped at `TITLE_STEM_FALLBACK_CANDIDATE_CAP`
    /// rows, ordered `modified_at DESC, id ASC` — otherwise the scan is
    /// O(all titled nodes), which now sits on a per-keystroke desktop-search
    /// path (see this function's caller). SQLite defines no row order for a
    /// plain scan, so a `LIMIT` with no `ORDER BY` would slice an arbitrary,
    /// effectively-insertion-order subset that could change between
    /// otherwise-identical calls; ordering by recency first makes the cutoff
    /// deterministic and biases the truncated pool toward nodes a user
    /// plausibly still cares about, and the `id ASC` tiebreak keeps it fully
    /// deterministic even when several candidates share a `modified_at`
    /// (e.g. a bulk import). Known degradation: a matching title that is
    /// older than the CAP-th most-recently-modified titled node is excluded
    /// from the candidate pool and never ranked, even though the exact same
    /// query would have found it before this cap existed.
    async fn query_nodes_title_stem_fallback(
        &self,
        search_q: &str,
        node_type: Option<&str>,
        include_archived: bool,
        (excluded, extra): (&[crate::models::CoreNodeType], &[String]),
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<Node>> {
        let query_tokens: Vec<String> = search_q
            .split_whitespace()
            .map(|t| {
                t.trim_matches(|c: char| !c.is_alphanumeric())
                    .to_lowercase()
            })
            .filter(|t| !t.is_empty() && !BM25_STOP_WORDS.contains(&t.as_str()))
            .take(BM25_MAX_TOKENS)
            .collect();

        if query_tokens.is_empty() {
            return Ok(Vec::new());
        }
        let query_stems: Vec<String> = query_tokens.iter().map(|t| Self::stem_word(t)).collect();

        // Subtype-aware, like the main path (ADR-078) — otherwise a title
        // search scoped to a base type would return its own instances from
        // `query_nodes` but silently narrow to exact matches the moment it
        // fell back to stem matching.
        let subtypes = self.resolve_query_subtypes(node_type).await?;
        let governed = format!(
            "{}{}{}",
            Self::and_default_query_conditions("", include_archived),
            Self::and_excluded_types("node_type", excluded),
            extra
                .iter()
                .map(|condition| format!(" AND {condition}"))
                .collect::<String>()
        );

        let (sql, params) = match (node_type, subtypes.as_deref()) {
            (Some(_), Some(types)) if types.len() > 1 => {
                let placeholders: Vec<String> =
                    (1..=types.len()).map(|i| format!("?{i}")).collect();
                (
                    format!(
                        "SELECT * FROM node WHERE title IS NOT NULL AND node_type IN ({}){governed} \
                         ORDER BY modified_at DESC, id ASC LIMIT {TITLE_STEM_FALLBACK_CANDIDATE_CAP}",
                        placeholders.join(", ")
                    ),
                    types
                        .iter()
                        .map(|t| libsql::Value::Text(t.clone()))
                        .collect(),
                )
            }
            (Some(nt), _) => (
                format!(
                    "SELECT * FROM node WHERE title IS NOT NULL AND node_type = ?1{governed} \
                     ORDER BY modified_at DESC, id ASC LIMIT {TITLE_STEM_FALLBACK_CANDIDATE_CAP}"
                ),
                vec![libsql::Value::Text(nt.to_string())],
            ),
            (None, _) => (
                format!(
                    "SELECT * FROM node WHERE title IS NOT NULL{governed} \
                     ORDER BY modified_at DESC, id ASC LIMIT {TITLE_STEM_FALLBACK_CANDIDATE_CAP}"
                ),
                vec![],
            ),
        };
        let candidates = self.query_nodes_from_sql(&sql, params).await?;

        // (node, number of distinct query stems it matched) — the match count
        // is the ranking key so a truncated result keeps the closest matches.
        let mut matched: Vec<(Node, usize)> = candidates
            .into_iter()
            .filter_map(|n| {
                let title_stems: std::collections::HashSet<String> = n
                    .title
                    .as_deref()
                    .unwrap_or("")
                    .split_whitespace()
                    .map(|w| {
                        Self::stem_word(
                            &w.trim_matches(|c: char| !c.is_alphanumeric())
                                .to_lowercase(),
                        )
                    })
                    .collect();
                let match_count = query_stems
                    .iter()
                    .filter(|qs| title_stems.contains(*qs))
                    .count();
                (match_count > 0).then_some((n, match_count))
            })
            .collect();

        matched.sort_by(|(_, a), (_, b)| b.cmp(a));
        let mut matched: Vec<Node> = matched.into_iter().map(|(n, _)| n).collect();

        if let Some(o) = offset {
            matched = matched.into_iter().skip(o).collect();
        }
        if let Some(l) = limit {
            matched.truncate(l);
        }
        Ok(matched)
    }

    /// Strip a common plural suffix from a lowercased word token, so two
    /// tokens that are the same word variant (e.g. "grocery" / "groceries",
    /// "task" / "tasks") stem to the same value.
    ///
    /// Deliberately conservative — a small, explicit suffix list rather than a
    /// full stemmer (Porter/Snowball). A fixed-length shared-prefix heuristic
    /// was tried first and rejected: it produced false positives on unrelated
    /// words that happen to share a stem-length prefix ("cart"/"carton",
    /// "part"/"party", "read"/"ready"). Suffix stripping avoids all of those
    /// because it only trims a recognized morpheme, not an arbitrary prefix
    /// length. Known gap: doesn't undo consonant-doubling gerunds
    /// ("run"/"running") or silent-e plurals ("date"/"dates") — those don't
    /// stem equal here, which is a false negative, not a false positive, so
    /// it's the safe direction to be wrong in for a fallback matcher.
    fn stem_word(w: &str) -> String {
        if w.len() > 4 && w.ends_with("ies") {
            return format!("{}y", &w[..w.len() - 3]);
        }
        if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("es") {
            return w[..w.len() - 1].to_string();
        }
        if w.len() > 4 && w.ends_with("es") {
            return w[..w.len() - 2].to_string();
        }
        w.to_string()
    }

    pub async fn get_children(&self, parent_id: &str) -> Result<Vec<Node>> {
        let mut rows = self.read().await?.query(
            "SELECT n.* FROM node n JOIN relationship r ON r.out_node = n.id WHERE r.in_node = ?1 AND r.relationship_type = 'has_child' ORDER BY json_extract(r.properties, '$.order') ASC",
            libsql::params![parent_id.to_string()],
        ).await.context("Failed to get children")?;

        let mut nodes = Vec::new();
        while let Some(row) = rows.next().await? {
            nodes.push(Self::row_to_node(&row)?);
        }
        Ok(nodes)
    }

    /// The replies to each of `comment_ids`, keyed by the comment, each list
    /// oldest first and then by id, read in one query. A comment with no
    /// replies has no entry.
    pub async fn get_replies_to(
        &self,
        comment_ids: &[String],
    ) -> Result<HashMap<String, Vec<Node>>> {
        let mut replies: HashMap<String, Vec<Node>> = HashMap::new();
        if comment_ids.is_empty() {
            return Ok(replies);
        }
        let ids_json = serde_json::to_string(comment_ids).context("Failed to encode ids")?;
        let mut rows = self
            .read()
            .await?
            .query(
                &replies_to_sql(),
                libsql::params![ids_json, crate::models::REPLY_TO],
            )
            .await
            .context("Failed to get the replies to several comments")?;
        while let Some(row) = rows.next().await? {
            let node = Self::row_to_node(&row)?;
            let comment_id: String = row
                .get(row.column_count() - 1)
                .context("Failed to read the comment a reply is to")?;
            replies.entry(comment_id).or_default().push(node);
        }
        Ok(replies)
    }

    pub async fn get_roots(
        &self,
        limit: Option<usize>,
        offset: Option<usize>,
        include_archived: bool,
    ) -> Result<Vec<Node>> {
        let limit_offset = match (limit, offset) {
            (None, None) => String::new(),
            (Some(l), None) => format!(" LIMIT {}", l),
            (None, Some(o)) => format!(" LIMIT -1 OFFSET {}", o),
            (Some(l), Some(o)) => format!(" LIMIT {} OFFSET {}", l, o),
        };

        let sql = format!(
            "SELECT * FROM node WHERE id NOT IN (SELECT out_node FROM relationship WHERE relationship_type = 'has_child'){} ORDER BY id ASC{}",
            Self::and_default_query_conditions("", include_archived),
            limit_offset
        );

        self.query_nodes_from_sql(&sql, ()).await
    }

    pub async fn get_parent(&self, child_id: &str) -> Result<Option<Node>> {
        let mut rows = self.read().await?.query(
            "SELECT n.* FROM node n JOIN relationship r ON r.in_node = n.id WHERE r.out_node = ?1 AND r.relationship_type = 'has_child' LIMIT 1",
            libsql::params![child_id.to_string()],
        ).await.context("Failed to get parent")?;

        if let Some(row) = rows.next().await? {
            Ok(Some(Self::row_to_node(&row)?))
        } else {
            Ok(None)
        }
    }

    pub async fn get_parent_id(&self, child_id: &str) -> Result<Option<String>> {
        let mut rows = self.read().await?.query(
            "SELECT in_node FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child' LIMIT 1",
            libsql::params![child_id.to_string()],
        ).await.context("Failed to get parent id")?;

        if let Some(row) = rows.next().await? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Returns the incoming `has_child` edge's own `modified_at` — the
    /// relationship row's timestamp, distinct from either endpoint node's
    /// `modified_at`. Neither `get_parent` nor `get_related_nodes_with_edges`
    /// exposes this: the former returns the parent node's own timestamp, the
    /// latter an edge's `properties` JSON, never `relationship.modified_at`
    /// itself. `None` if the node currently has no parent edge.
    pub async fn get_parent_edge_modified_at(
        &self,
        child_id: &str,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut rows = self.read().await?.query(
            "SELECT modified_at FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child' LIMIT 1",
            libsql::params![child_id.to_string()],
        ).await.context("Failed to get parent edge modified_at")?;

        if let Some(row) = rows.next().await? {
            let modified_at_str: String = row.get(0)?;
            let modified_at = DateTime::parse_from_rfc3339(&modified_at_str)
                .with_context(|| {
                    format!(
                        "Invalid relationship modified_at timestamp: {}",
                        modified_at_str
                    )
                })?
                .with_timezone(&Utc);
            Ok(Some(modified_at))
        } else {
            Ok(None)
        }
    }

    /// Whether `node_id` names a node that takes part (ADR-087 §2). False
    /// for an archived node and for one that doesn't exist.
    pub async fn node_participates(&self, node_id: &str) -> Result<bool> {
        let sql = format!(
            "SELECT 1 FROM node WHERE id = ?1 AND {} LIMIT 1",
            crate::governance::participates_sql("")
        );
        let mut rows = self
            .read()
            .await?
            .query(&sql, libsql::params![node_id.to_string()])
            .await
            .context("Failed to read node participation")?;
        Ok(rows.next().await?.is_some())
    }

    pub async fn get_node_type(&self, node_id: &str) -> Result<Option<String>> {
        let mut rows = self
            .read()
            .await?
            .query(
                "SELECT node_type FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![node_id.to_string()],
            )
            .await
            .context("Failed to get node type")?;

        if let Some(row) = rows.next().await? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    pub async fn get_nodes_in_subtree(&self, root_id: &str) -> Result<Vec<Node>> {
        let (all_nodes, _) = self.get_subtree_with_relationships(root_id).await?;
        Ok(all_nodes.into_iter().filter(|n| n.id != root_id).collect())
    }

    pub async fn get_subtree_with_relationships(
        &self,
        root_id: &str,
    ) -> Result<(Vec<Node>, Vec<RelationshipRecord>)> {
        self.get_subtree_with_relationships_to_depth(root_id, 100)
            .await
    }

    /// [`Self::get_subtree_with_relationships`] for the descendants at most
    /// `max_depth` levels below the root (its children are level 1), so a
    /// read that keeps only the top of a tree does not fetch the rest.
    pub async fn get_subtree_with_relationships_to_depth(
        &self,
        root_id: &str,
        max_depth: usize,
    ) -> Result<(Vec<Node>, Vec<RelationshipRecord>)> {
        self.get_subtrees_with_relationships_to_depth(&[root_id.to_string()], max_depth)
            .await
    }

    /// Fetch the subtrees (roots, all descendants up to depth 100, and all
    /// `has_child` edges within them) for several roots in one batched pass.
    pub async fn get_subtrees_with_relationships(
        &self,
        root_ids: &[String],
    ) -> Result<(Vec<Node>, Vec<RelationshipRecord>)> {
        self.get_subtrees_with_relationships_to_depth(root_ids, 100)
            .await
    }

    /// Batched [`Self::get_subtree_with_relationships_to_depth`] across
    /// `root_ids`. Runs one recursive CTE, one chunked node fetch, and (when
    /// any root has descendants) one chunked relationship fetch, regardless
    /// of how many roots are requested.
    pub async fn get_subtrees_with_relationships_to_depth(
        &self,
        root_ids: &[String],
        max_depth: usize,
    ) -> Result<(Vec<Node>, Vec<RelationshipRecord>)> {
        if root_ids.is_empty() {
            return Ok((vec![], vec![]));
        }

        let start = std::time::Instant::now();

        // WITH RECURSIVE to collect all descendants. Scoped so the cursor drops
        // before subsequent queries check out another reader connection —
        // see `ReadRows` in `connections.rs`.
        let mut seen: HashSet<String> = HashSet::with_capacity(root_ids.len());
        let mut all_ids: Vec<String> = Vec::with_capacity(root_ids.len());
        for root_id in root_ids {
            if seen.insert(root_id.clone()) {
                all_ids.push(root_id.clone());
            }
        }
        let roots_json =
            serde_json::to_string(&all_ids).context("Failed to encode subtree root ids")?;
        let mut has_descendants = false;
        {
            let mut id_rows = self
                .read()
                .await?
                .query(
                    SUBTREE_DESCENDANTS_TO_DEPTH_SQL,
                    libsql::params![roots_json, max_depth as i64],
                )
                .await
                .context("Failed to query descendants")?;

            while let Some(row) = id_rows.next().await? {
                let id: String = row.get(0)?;
                has_descendants = true;
                if seen.insert(id.clone()) {
                    all_ids.push(id);
                }
            }
        }

        if !has_descendants && all_ids.len() == 1 {
            // Single childless root — verify it exists.
            let root = match self.get_node(&all_ids[0]).await? {
                Some(n) => n,
                None => return Ok((vec![], vec![])),
            };
            return Ok((vec![root], vec![]));
        }

        // Fetch all nodes. Chunk under SQLite's compiled SQLITE_MAX_VARIABLE_NUMBER
        // (32766) — a subtree with more descendants than that would otherwise fail
        // to prepare, making a subtree too large to delete also too large to open.
        const ID_CHUNK: usize = 900;
        let mut all_nodes = Vec::with_capacity(all_ids.len());
        for chunk in all_ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let sql = format!(
                "SELECT * FROM node WHERE id IN ({})",
                placeholders.join(", ")
            );
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            let mut node_rows = self
                .read()
                .await?
                .query(&sql, params)
                .await
                .context("Failed to fetch subtree nodes")?;
            while let Some(row) = node_rows.next().await? {
                all_nodes.push(Self::row_to_node(&row)?);
            }
        }

        if all_nodes.is_empty() || !has_descendants {
            return Ok((all_nodes, vec![]));
        }

        // Fetch relationships within subtree, same chunking.
        let mut relationships = Vec::new();
        for chunk in all_ids.chunks(ID_CHUNK) {
            let rel_placeholders: Vec<String> =
                (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let rel_sql = format!(
                "SELECT id, in_node, out_node, relationship_type, properties FROM relationship WHERE in_node IN ({}) AND relationship_type = 'has_child'",
                rel_placeholders.join(", ")
            );
            let rel_params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            let mut rel_rows = self
                .read()
                .await?
                .query(&rel_sql, rel_params)
                .await
                .context("Failed to fetch subtree relationships")?;
            while let Some(row) = rel_rows.next().await? {
                relationships.push(Self::row_to_relationship(&row)?);
            }
        }

        tracing::debug!(
            "get_subtrees_with_relationships: {:?} for {} root(s) ({} nodes)",
            start.elapsed(),
            root_ids.len(),
            all_nodes.len()
        );

        Ok((all_nodes, relationships))
    }

    /// Refuse a `has_child` edge `parent_id → child_id` that would make
    /// `child_id` its own ancestor: `parent_id` is `child_id` itself or one of
    /// its descendants. Checked at every store site that attaches an existing
    /// node to a parent — `move_node`, `append_child_edge`, and the `has_child`
    /// branch of `create_generic_relationship` (and its `_in_tx` twin).
    pub(crate) async fn validate_no_cycle(&self, parent_id: &str, child_id: &str) -> Result<()> {
        if parent_id == child_id {
            return Err(has_child_cycle_violation(parent_id, child_id));
        }
        let mut rows = self
            .read()
            .await?
            .query(
                HAS_CHILD_CYCLE_SQL,
                libsql::params![child_id.to_string(), parent_id.to_string()],
            )
            .await
            .context("Failed to check for cycles")?;
        if rows.next().await?.is_some() {
            return Err(has_child_cycle_violation(parent_id, child_id));
        }
        Ok(())
    }

    /// `_in_tx` twin of [`Self::validate_no_cycle`] (ADR-069 §1a): reads
    /// through `tx.conn()`, so a `has_child` edge written earlier in the same
    /// transaction counts toward the cycle.
    pub(crate) async fn validate_no_cycle_in_tx(
        tx: &Tx<'_>,
        parent_id: &str,
        child_id: &str,
    ) -> Result<()> {
        Self::validate_no_cycle_on_conn(tx.conn(), parent_id, child_id).await
    }

    /// Cycle check over an explicit connection, for write paths that hold a
    /// raw transaction rather than a [`Tx`].
    pub(crate) async fn validate_no_cycle_on_conn(
        conn: &libsql::Connection,
        parent_id: &str,
        child_id: &str,
    ) -> Result<()> {
        if parent_id == child_id {
            return Err(has_child_cycle_violation(parent_id, child_id));
        }
        let mut rows = conn
            .query(
                HAS_CHILD_CYCLE_SQL,
                libsql::params![child_id.to_string(), parent_id.to_string()],
            )
            .await
            .context("Failed to check for cycles")?;
        if rows.next().await?.is_some() {
            return Err(has_child_cycle_violation(parent_id, child_id));
        }
        Ok(())
    }

    /// Cycle guard for collection-hierarchy `member_of` edges. The
    /// `has_child` tree has `validate_no_cycle`, but collection hierarchy is built
    /// from `member_of` (a sub-collection is a member_of its parent) and had no
    /// equivalent — so `a member_of b` + `b member_of a` produced a cycle in the
    /// supposed DAG, which now makes the recursive members walk loop.
    ///
    /// `member_of` stores in_node = child/member, out_node = parent/collection.
    /// Adding `source member_of target` makes `target` an ancestor of `source`;
    /// that is a cycle iff `target` is already a DESCENDANT of `source`. Walk the
    /// member_of subtree downward from `source` (out_node = current → in_node =
    /// child) and fail if it reaches `target`. A self-edge is trivially a cycle.
    pub async fn validate_no_member_of_cycle(
        &self,
        source_id: &str,
        target_id: &str,
    ) -> Result<()> {
        if source_id == target_id {
            return Err(anyhow::anyhow!(
                "collection_cycle: '{}' cannot be a member of itself",
                source_id
            ));
        }
        let mut rows = self
            .read()
            .await?
            .query(
                MEMBER_OF_CYCLE_SQL,
                libsql::params![source_id.to_string(), target_id.to_string()],
            )
            .await
            .context("Failed to check for member_of cycle")?;
        if rows.next().await?.is_some() {
            return Err(anyhow::anyhow!(
                "collection_cycle: '{}' is already a descendant of '{}', so making it the parent would create a cycle",
                target_id,
                source_id
            ));
        }
        Ok(())
    }

    /// `_in_tx` twin of [`Self::validate_no_member_of_cycle`] (ADR-069 §1a).
    /// Needed by invariant-rule `add_relationship` actions (ADR-060 §1): a
    /// `member_of` edge added earlier in the SAME transaction — by an
    /// earlier action in this rule, or by a different invariant rule matched
    /// by the same trigger — is invisible to the pooled-reader version this
    /// mirrors, so a two-edge cycle formed entirely within one transaction
    /// (`A member_of B` then `B member_of A`) would go undetected by it.
    pub(crate) async fn validate_no_member_of_cycle_in_tx(
        tx: &Tx<'_>,
        source_id: &str,
        target_id: &str,
    ) -> Result<()> {
        if source_id == target_id {
            return Err(anyhow::anyhow!(
                "collection_cycle: '{}' cannot be a member of itself",
                source_id
            ));
        }
        let mut rows = tx
            .conn()
            .query(
                MEMBER_OF_CYCLE_SQL,
                libsql::params![source_id.to_string(), target_id.to_string()],
            )
            .await
            .context("Failed to check for member_of cycle")?;
        if rows.next().await?.is_some() {
            return Err(anyhow::anyhow!(
                "collection_cycle: '{}' is already a descendant of '{}', so making it the parent would create a cycle",
                target_id,
                source_id
            ));
        }
        Ok(())
    }

    /// Re-spread a parent's `has_child` order keys to `1.0, 2.0, …, n` in their
    /// current `(order, id)` sequence, leaving every other edge property intact.
    ///
    /// Callers run it on their transaction — `move_node`'s own or an `_in_tx`
    /// caller's — so the re-spread commits or rolls back with the edge write
    /// that follows, and the caller's re-read or index arithmetic sees these
    /// new keys. The `(order, id)` sequence is the one callers must read
    /// siblings in for index `i` to map to key `i + 1`.
    ///
    /// Returns each child whose key changed, with its new key, for the caller
    /// to hand back in [`ChildPlacement::respread`]. A child already on its
    /// target key is left untouched and not returned.
    async fn respread_children(
        conn: &libsql::Connection,
        parent_id: &str,
    ) -> Result<Vec<(String, f64)>> {
        let mut rows = conn
            .query(
                "UPDATE relationship SET properties = json_set(properties, '$.order', ranked.new_order) \
                 FROM (SELECT id, CAST(ROW_NUMBER() OVER (ORDER BY json_extract(properties, '$.order') ASC, id ASC) AS REAL) AS new_order \
                       FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child') AS ranked \
                 WHERE relationship.id = ranked.id \
                   AND json_extract(relationship.properties, '$.order') IS NOT ranked.new_order \
                 RETURNING out_node, json_extract(properties, '$.order')",
                libsql::params![parent_id.to_string()],
            )
            .await
            .context("Failed to rebalance sibling order")?;
        let mut respread = Vec::new();
        while let Some(row) = rows.next().await? {
            respread.push((row.get::<String>(0)?, row.get::<f64>(1)?));
        }
        Ok(respread)
    }

    /// The guards a `has_child` edge onto an *existing* node must pass, for
    /// `(parent id, child id)` edges. Called at every store-level site that
    /// attaches an existing node to a parent — `move_node`,
    /// `bulk_create_has_child`, and the relationship API's `has_child` inserts
    /// (`append_child_edge`, `create_generic_relationship` and its `_in_tx`
    /// twin) — so every reparent path returns a readable refusal.
    ///
    /// **The structural rules** (ADR-089): the child's `parent` rule and the
    /// parent's `children` rule, see [`Self::assert_has_child_edges_allowed`].
    /// The database triggers back them up on every write path.
    ///
    /// **Root-only content membership** (ADR-059 §2): a node that holds a
    /// `member_of` edge is a root member and must not be given a parent — that
    /// would make it a forbidden interior member with no `member_of` write for
    /// the store's forward guard (`assert_root_only_membership`) to catch.
    /// Rejects rather than dropping the membership (a node can belong to
    /// several collections, and dropping one would silently undo the user's
    /// filing). `person` nodes are exempt: a person's membership says who
    /// belongs to a collection, not where content is filed. (Fresh-node attach
    /// sites can't pre-hold a membership; `move_children_to_parent` only moves
    /// already-interior nodes.)
    pub(crate) async fn assert_may_gain_parent(&self, edges: &[(&str, &str)]) -> Result<()> {
        self.assert_has_child_edges_allowed(edges).await?;
        let node_ids: Vec<&str> = edges.iter().map(|(_, child)| *child).collect();
        for chunk in may_gain_parent_chunks(&node_ids) {
            let (sql, params) = may_gain_parent_query(&chunk);
            // Drain and drop the cursor before `get_node_memberships` checks out a
            // second reader connection — see `ReadRows` in `connections.rs`.
            let offender: Option<String> = {
                let mut rows = self
                    .read()
                    .await?
                    .query(&sql, params)
                    .await
                    .context("Failed to validate root-only membership on reparent")?;
                match rows.next().await? {
                    Some(row) => Some(row.get(0)?),
                    None => None,
                }
            };
            if let Some(offender) = offender {
                let memberships = self.get_node_memberships(&offender).await?;
                return Err(may_gain_parent_violation(offender, memberships));
            }
        }
        Ok(())
    }

    /// `_in_tx` twin of [`Self::assert_may_gain_parent`] (ADR-069 §1a): reads
    /// through `tx.conn()`, so a membership or node written earlier in the same
    /// transaction is seen.
    pub(crate) async fn assert_may_gain_parent_in_tx(
        tx: &Tx<'_>,
        edges: &[(&str, &str)],
    ) -> Result<()> {
        Self::assert_has_child_edges_allowed_in_tx(tx, edges).await?;
        let node_ids: Vec<&str> = edges.iter().map(|(_, child)| *child).collect();
        for chunk in may_gain_parent_chunks(&node_ids) {
            let (sql, params) = may_gain_parent_query(&chunk);
            let offender: Option<String> = {
                let mut rows = tx
                    .conn()
                    .query(&sql, params)
                    .await
                    .context("Failed to validate root-only membership on reparent")?;
                match rows.next().await? {
                    Some(row) => Some(row.get(0)?),
                    None => None,
                }
            };
            if let Some(offender) = offender {
                let memberships = Self::get_node_memberships_in_tx(tx, &offender).await?;
                return Err(may_gain_parent_violation(offender, memberships));
            }
        }
        Ok(())
    }

    /// Move `node_id` under `new_parent_id` (or make it a root when `None`),
    /// placed after `insert_after_sibling_id` (first when `None`), as its own
    /// transaction. See [`Self::move_node_in_tx`].
    pub async fn move_node(
        &self,
        node_id: &str,
        new_parent_id: Option<&str>,
        insert_after_sibling_id: Option<&str>,
    ) -> Result<ChildPlacement> {
        let node_id = node_id.to_string();
        let new_parent_id = new_parent_id.map(str::to_string);
        let insert_after_sibling_id = insert_after_sibling_id.map(str::to_string);
        self.with_transaction(move |tx| {
            Box::pin(async move {
                Self::move_node_in_tx(
                    tx,
                    &node_id,
                    new_parent_id.as_deref(),
                    insert_after_sibling_id.as_deref(),
                )
                .await
                .map(|moved| moved.placement)
            })
        })
        .await
    }

    /// `_in_tx` twin of [`Self::move_node`] (ADR-069 §1a), so the service can
    /// commit the move together with the node's version bump.
    ///
    /// Every read the move is decided from — node and parent existence, the
    /// current parent, the tree guards and the sibling order — goes through
    /// `tx`, under the write guard it holds. The same-parent/cross-parent
    /// decision and the edge write therefore see the same state: a concurrent
    /// reparent cannot land between them and leave the same-parent `UPDATE`
    /// matching no edge. Any sibling re-spread rolls back with the rest of the
    /// transaction, so a failed edge write or a later failure in the caller's
    /// unit of work never leaves rewritten keys that no event reports.
    pub(crate) async fn move_node_in_tx(
        tx: &Tx<'_>,
        node_id: &str,
        new_parent_id: Option<&str>,
        insert_after_sibling_id: Option<&str>,
    ) -> Result<NodeMove> {
        if !Self::node_exists_in_tx(tx, node_id).await? {
            return Err(anyhow::anyhow!("Node not found: {}", node_id));
        }

        let current_parent_id = Self::get_parent_id_in_tx(tx, node_id).await?;
        let is_same_parent_reorder = new_parent_id == current_parent_id.as_deref();

        if let Some(parent_id) = new_parent_id {
            if !Self::node_exists_in_tx(tx, parent_id).await? {
                return Err(anyhow::anyhow!("Parent node not found: {}", parent_id));
            }
            Self::validate_no_cycle_in_tx(tx, parent_id, node_id).await?;
            // The structural rules, and ADR-059 §2: a member cannot be moved
            // into an interior position.
            Self::assert_may_gain_parent_in_tx(tx, &[(parent_id, node_id)]).await?;
        } else if current_parent_id.is_some() {
            // A node whose type needs a parent cannot be made a root. No
            // trigger sees this: the move only deletes an edge.
            Self::assert_node_may_be_root_in_tx(tx, node_id).await?;
        }

        let tx = tx.conn();
        let node_id = node_id.to_string();
        let new_parent_id = new_parent_id.map(str::to_string);
        let insert_after_sibling_id = insert_after_sibling_id.map(str::to_string);

        let mut respread = Vec::new();
        let new_order = if let Some(ref parent_id) = new_parent_id {
            // Get ordered siblings excluding the moving node
            let mut rows = tx.query(
                "SELECT out_node, json_extract(properties, '$.order') as ord FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child' AND out_node != ?2 ORDER BY json_extract(properties, '$.order') ASC",
                libsql::params![parent_id.clone(), node_id.clone()],
            ).await.context("Failed to get sibling relationships")?;

            let mut siblings: Vec<(String, f64)> = Vec::new();
            while let Some(row) = rows.next().await? {
                let child_id: String = row.get(0)?;
                let ord = edge_order(&row, 1)?;
                siblings.push((child_id, ord.unwrap_or(0.0)));
            }

            if let Some(after_id) = insert_after_sibling_id {
                if let Some(after_index) = siblings.iter().position(|(id, _)| id == &after_id) {
                    let prev_order = siblings[after_index].1;
                    let next_order = siblings.get(after_index + 1).map(|(_, o)| *o);

                    if let Some(next) = next_order {
                        if (next - prev_order) < FractionalOrderCalculator::MIN_GAP {
                            // The moving node's own key is overwritten below, so
                            // only its siblings' rewritten keys are reported.
                            respread = Self::respread_children(tx, parent_id)
                                .await?
                                .into_iter()
                                .filter(|(id, _)| id != &node_id)
                                .collect();
                            // Re-query after rebalancing
                            let mut rows2 = tx.query(
                                "SELECT out_node, json_extract(properties, '$.order') as ord FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child' AND out_node != ?2 ORDER BY json_extract(properties, '$.order') ASC",
                                libsql::params![parent_id.clone(), node_id.clone()],
                            ).await.context("Failed to get siblings after rebalancing")?;
                            let mut siblings2: Vec<(String, f64)> = Vec::new();
                            while let Some(row) = rows2.next().await? {
                                let cid: String = row.get(0)?;
                                let ord = edge_order(&row, 1)?;
                                siblings2.push((cid, ord.unwrap_or(0.0)));
                            }
                            if let Some(after_index2) =
                                siblings2.iter().position(|(id, _)| id == &after_id)
                            {
                                let prev2 = siblings2[after_index2].1;
                                let next2 = siblings2.get(after_index2 + 1).map(|(_, o)| *o);
                                FractionalOrderCalculator::calculate_order(Some(prev2), next2)
                            } else {
                                let last = siblings2.last().map(|(_, o)| *o);
                                FractionalOrderCalculator::calculate_order(last, None)
                            }
                        } else {
                            FractionalOrderCalculator::calculate_order(Some(prev_order), next_order)
                        }
                    } else {
                        FractionalOrderCalculator::calculate_order(Some(prev_order), None)
                    }
                } else {
                    let last = siblings.last().map(|(_, o)| *o);
                    FractionalOrderCalculator::calculate_order(last, None)
                }
            } else {
                let first = siblings.first().map(|(_, o)| *o);
                FractionalOrderCalculator::calculate_order(None, first)
            }
        } else {
            0.0
        };

        let now = Utc::now().to_rfc3339();

        if let Some(ref parent_id) = new_parent_id {
            if is_same_parent_reorder {
                tx.execute(
                    "UPDATE relationship SET properties = json_set(properties, '$.order', ?1), version = version + 1, modified_at = ?2 WHERE in_node = ?3 AND out_node = ?4 AND relationship_type = 'has_child'",
                    libsql::params![new_order, now, parent_id.clone(), node_id.clone()],
                ).await.context("Failed to update relationship order")?;
            } else {
                // Cross-parent move: delete the old has_child edge, create the new
                // one. Both run in the move's transaction — if the INSERT fails
                // (constraint / IO / crash / cancel) after the DELETE, the node
                // must not be left with NO has_child edge: a silently-orphaned root.
                let rel_id = uuid::Uuid::new_v4().to_string();
                let props = serde_json::json!({"order": new_order}).to_string();
                tx.execute(
                    "DELETE FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child'",
                    libsql::params![node_id.clone()],
                ).await.context("Failed to delete old parent relationship")?;
                tx.execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
                    libsql::params![rel_id, parent_id.clone(), node_id.clone(), props, now.clone(), now],
                ).await.context("Failed to create new parent relationship")?;
            }
        } else {
            // Make root: delete parent relationship
            tx.execute(
                "DELETE FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child'",
                libsql::params![node_id.clone()],
            )
            .await
            .context("Failed to delete parent relationship")?;
        }

        Ok(NodeMove {
            former_parent: current_parent_id,
            placement: ChildPlacement {
                order: new_order,
                respread,
            },
        })
    }

    /// `_in_tx` twin of [`Self::node_exists`].
    async fn node_exists_in_tx(tx: &Tx<'_>, id: &str) -> Result<bool> {
        let mut rows = tx
            .conn()
            .query(
                "SELECT 1 FROM node WHERE id = ?1 LIMIT 1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to check node existence")?;
        Ok(rows.next().await?.is_some())
    }

    /// Re-parent an ordered set of existing children to `new_parent_id` inside
    /// `tx`. Validates each child's version using `SELECT changes()` after a
    /// version-gated DELETE, then, like [`Self::move_node_in_tx`], refuses a
    /// child the new parent sits under (a cycle), read through `tx` under the
    /// write guard. A caller's pooled cycle check before the transaction only
    /// fails fast: a crossing move can commit between it and this write.
    ///
    /// Returns the assigned fractional order for each child, preserving input
    /// array order as sibling order under the new parent, or
    /// `Ok(Err(VersionConflict))` carrying the first mismatched child's
    /// expected and persisted versions. On a conflict, edges for earlier
    /// children have already been swapped in `tx`: the caller must turn the
    /// conflict into an `Err` from its transaction closure so every one of
    /// them rolls back (all-or-nothing OCC).
    ///
    /// `_in_tx` only (ADR-069 §1a): the service composes the version bumps and
    /// event emission into the same transaction, so edges and bumps commit
    /// together or not at all.
    pub(crate) async fn move_children_to_parent_in_tx(
        tx: &Tx<'_>,
        new_parent_id: &str,
        children: &[(&str, i64)],
    ) -> Result<std::result::Result<Vec<f64>, VersionConflict>> {
        if children.is_empty() {
            return Ok(Ok(Vec::new()));
        }

        let now = Utc::now().to_rfc3339();

        // The transaction's write guard is held across the existing-max-order
        // read → compute → write below, so a concurrent move/create under the
        // same parent cannot assign a colliding key.
        let db = tx.conn();

        // Append the moved children AFTER new_parent_id's existing children: read
        // the current max has_child order under the new parent and seed the
        // sequence from it. Previously this assigned 1.0, 2.0, 3.0… ignoring
        // existing siblings, so moving into a NON-EMPTY parent collided their
        // order keys even single-threaded.
        let existing_max: Option<f64> = {
            let mut rows = db.query(
                "SELECT json_extract(properties, '$.order') as ord FROM relationship WHERE in_node = ?1 AND relationship_type = 'has_child' ORDER BY json_extract(properties, '$.order') DESC LIMIT 1",
                libsql::params![new_parent_id.to_string()],
            ).await.context("Failed to read existing child order for move_children_to_parent")?;
            if let Some(row) = rows.next().await? {
                Some(edge_order(&row, 0)?.unwrap_or(0.0))
            } else {
                None
            }
        };

        // Compute sequential fractional orders: the first appended after
        // `existing_max` (or from scratch when the parent is empty), each
        // subsequent after the previously assigned order.
        let mut orders: Vec<f64> = Vec::with_capacity(children.len());
        for _ in 0..children.len() {
            let prev = orders.last().copied().or(existing_max);
            orders.push(FractionalOrderCalculator::calculate_order(prev, None));
        }

        for ((child_id, expected_version), &order) in children.iter().zip(orders.iter()) {
            let child_id = child_id.to_string();

            // Delete the old has_child edge only if the node's version matches.
            // If no rows are affected the version has been bumped by a concurrent
            // writer — detect that with SELECT changes() and abort the transaction.
            db.execute(
                "DELETE FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child' AND EXISTS (SELECT 1 FROM node WHERE id = ?1 AND version = ?2)",
                libsql::params![child_id.clone(), *expected_version],
            )
            .await
            .context("Failed to delete old has_child edge")?;

            // Verify the DELETE actually removed a row (i.e. the version matched).
            let mut changes_rows = db
                .query("SELECT changes()", libsql::params![])
                .await
                .context("Failed to query changes()")?;
            let affected: i64 = match changes_rows.next().await? {
                Some(row) => row.get(0)?,
                None => return Err(anyhow::anyhow!("SELECT changes() returned no row")),
            };
            if affected == 0 {
                // Nothing was deleted: either the version moved on, or the
                // child has no has_child edge to replace. Read the persisted
                // version in this same transaction to tell them apart.
                let mut version_rows = db
                    .query(
                        "SELECT version FROM node WHERE id = ?1",
                        libsql::params![child_id.clone()],
                    )
                    .await
                    .context("Failed to read child version after a gated DELETE")?;
                let actual: i64 = match version_rows.next().await? {
                    Some(row) => row.get(0)?,
                    None => {
                        return Err(anyhow::anyhow!(
                            "Node not found while moving children: {}",
                            child_id
                        ))
                    }
                };
                if actual != *expected_version {
                    return Ok(Err(VersionConflict {
                        node_id: child_id,
                        expected: *expected_version,
                        actual,
                    }));
                }
                return Err(anyhow::anyhow!(
                    "Node '{}' has no parent edge to replace",
                    child_id
                ));
            }

            Self::validate_no_cycle_in_tx(tx, new_parent_id, &child_id).await?;

            // Insert new has_child edge under new_parent_id.
            let rel_id = uuid::Uuid::new_v4().to_string();
            let rel_props = serde_json::json!({"order": order}).to_string();
            db.execute(
                "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
                libsql::params![
                    rel_id,
                    new_parent_id.to_string(),
                    child_id,
                    rel_props,
                    now.clone(),
                    now.clone()
                ],
            )
            .await
            .context("Failed to insert new has_child edge")?;
        }

        Ok(Ok(orders))
    }

    pub async fn get_schema(&self, node_type: &str) -> Result<Option<Value>> {
        let node = self.get_node(node_type).await?;
        Ok(node.map(|n| n.properties))
    }

    /// Migrate a schema field rename's node property data (ADR-069 §1a/S3,
    /// closing F3), run against the caller's `tx` — this is what lets
    /// `NodeService::rename_schema_field`'s data migration and the
    /// schema-definition rewrite that follows it (`update_node_unchecked_in_tx`)
    /// land in one `NodeService`-level transaction, so a failure in the
    /// second step rolls back the first instead of leaving instance data
    /// rekeyed under a name the schema no longer declares.
    ///
    /// No non-`_in_tx` sibling exists: `NodeService::rename_schema_field` is
    /// the only production and test caller, and it always goes through
    /// `with_transaction`, so a standalone opens-its-own-transaction variant
    /// would have no caller.
    ///
    /// Under ADR-078's per-owner property-bucket model, a subtype instance
    /// (e.g. a `bug` node where `bug extends task`) stores its inherited
    /// `task` fields under the `task` bucket key — the SAME key a `task`
    /// instance uses — not under `bug`. Renaming a `task` field must
    /// therefore rekey every descendant instance's `task` bucket too, not
    /// just rows whose own `node_type` literally equals `task`; the bucket
    /// key rewritten stays `type_id` regardless of which row is touched.
    ///
    /// Every migrated row gets a `version` bump, same as any other write to
    /// a node's properties: a client holding a pre-rename copy must fail its
    /// optimistic-concurrency check rather than pass it against an unchanged
    /// version and write the old field key back.
    pub(crate) async fn rename_schema_field_in_tx(
        tx: &Tx<'_>,
        type_id: &str,
        from: &str,
        to: &str,
    ) -> Result<u64> {
        if from.is_empty() || to.is_empty() {
            return Err(anyhow::anyhow!("Field names must not be empty"));
        }
        if from == to {
            return Err(anyhow::anyhow!(
                "Source and destination field names are the same: '{}'",
                from
            ));
        }

        // `type_id`'s full descendant closure, including `type_id` itself
        // (see the doc above). `MAX_EXTENDS_DEPTH` bounds chain depth, not
        // branching factor, so the closure is chunked under SQLite's
        // bound-parameter ceiling like this file's `id IN (...)` call sites.
        let subtypes = Self::get_subtype_closure_in_tx(tx, type_id).await?;
        // The closure always contains the seed itself (the walk's base
        // case); an empty one would mean that contract broke, and would
        // silently migrate zero rows while the caller still rewrites the
        // schema definition.
        debug_assert!(
            !subtypes.is_empty(),
            "rename_schema_field_in_tx: descendant closure must include the seed type"
        );

        let mut affected = 0u64;
        let now = Utc::now().to_rfc3339();

        const TYPE_CHUNK: usize = 900;
        for chunk in subtypes.chunks(TYPE_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{i}")).collect();
            let params: Vec<libsql::Value> =
                chunk.iter().cloned().map(libsql::Value::Text).collect();
            let mut rows = tx
                .conn()
                .query(
                    &format!(
                        "SELECT id, properties FROM node WHERE node_type IN ({})",
                        placeholders.join(", ")
                    ),
                    params,
                )
                .await
                .context("Failed to fetch nodes for field rename")?;

            // Drain before updating: the UPDATEs below run on the same
            // transaction connection.
            let mut nodes: Vec<(String, Value)> = Vec::new();
            while let Some(row) = rows.next().await? {
                let id: String = row.get(0)?;
                let props_str: String = row.get(1)?;
                let props: Value =
                    serde_json::from_str(&props_str).unwrap_or(serde_json::json!({}));
                nodes.push((id, props));
            }
            drop(rows);

            for (node_id, mut properties) in nodes {
                let had_field = if let Some(ns_obj) = properties
                    .as_object_mut()
                    .and_then(|p| p.get_mut(type_id))
                    .and_then(|ns| ns.as_object_mut())
                {
                    if let Some(value) = ns_obj.remove(from) {
                        ns_obj.insert(to.to_string(), value);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                if had_field {
                    let props_json = serde_json::to_string(&properties)
                        .context("Failed to serialize properties")?;
                    tx.conn()
                        .execute(
                            "UPDATE node SET properties = ?1, modified_at = ?2, \
                             version = version + 1 WHERE id = ?3",
                            libsql::params![props_json, now.clone(), node_id],
                        )
                        .await
                        .context("Failed to update node during field rename")?;
                    affected += 1;
                }
            }
        }

        Ok(affected)
    }

    /// The value write validation will see for each of `fields` — declared by
    /// `owner` — on every instance of `scan_root` and of every subtype
    /// extending it: one [`EffectiveFieldValue`] per node and field, with
    /// `value: None` where no bucket in scope holds the name. A resolved null
    /// is left out — it satisfies every declaration, `required` included.
    /// `owner` is `scan_root` itself or one of its ancestors.
    ///
    /// Under ADR-078's per-owner buckets an instance stores the fields `owner`
    /// declares under the `owner` key, whatever its own `node_type`. Each
    /// value is resolved the way `NodeService::validate_node_with_fields`
    /// merges buckets — walking from the row's own type up the `extends`
    /// chain to `owner`, nearest bucket holding the name wins, even when it
    /// holds null. A leftover value in a nearer bucket therefore shadows the
    /// `owner` one here exactly as it does on write.
    ///
    /// Run on the caller's `tx`: it sees that transaction's own writes (a
    /// rename's just-migrated rows, a just-rewritten `extends` edge), and no
    /// other instance write can land between this read and the caller's
    /// commit under the store's single writer guard.
    pub(crate) async fn get_effective_field_values_in_tx(
        tx: &Tx<'_>,
        scan_root: &str,
        owner: &str,
        fields: &[String],
    ) -> Result<Vec<EffectiveFieldValue>> {
        let subtypes = Self::get_subtype_closure_in_tx(tx, scan_root).await?;
        let parents = Self::get_extends_parent_map_in_tx(tx).await?;
        // Each subtype's full ancestor chain, nearest first — the same scope
        // the validator merges, so a bucket above `owner` holding the name
        // (left from an ancestor that once declared it) is seen here exactly
        // as it is on write. `owner` is on `scan_root`'s chain, so every
        // subtype's chain reaches it; one that doesn't is not under `owner`
        // at all and is skipped rather than judged against a declaration it
        // doesn't inherit.
        let lookup = |t: &str| parents.get(t).cloned();
        let chains: std::collections::HashMap<&str, Vec<String>> = subtypes
            .iter()
            .filter_map(|subtype| {
                let chain = crate::schema::extends_chain::resolve_ancestor_chain(subtype, &lookup);
                chain
                    .iter()
                    .any(|t| t == owner)
                    .then_some((subtype.as_str(), chain))
            })
            .collect();
        let mut values = Vec::new();

        const TYPE_CHUNK: usize = 900;
        for chunk in subtypes.chunks(TYPE_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{i}")).collect();
            let params: Vec<libsql::Value> =
                chunk.iter().cloned().map(libsql::Value::Text).collect();
            let mut rows = tx
                .conn()
                .query(
                    &format!(
                        "SELECT id, node_type, properties FROM node WHERE node_type IN ({})",
                        placeholders.join(", ")
                    ),
                    params,
                )
                .await
                .context("Failed to fetch nodes for field value check")?;

            while let Some(row) = rows.next().await? {
                let id: String = row.get(0)?;
                let node_type: String = row.get(1)?;
                let props_str: String = row.get(2)?;
                let props: Value = serde_json::from_str(&props_str)
                    .with_context(|| format!("Node '{id}' has unparseable properties"))?;

                let Some(chain) = chains.get(node_type.as_str()) else {
                    continue;
                };

                for field in fields {
                    let resolved = chain.iter().find_map(|scope| {
                        props
                            .get(scope.as_str())
                            .and_then(Value::as_object)
                            .and_then(|bucket| bucket.get(field))
                            .map(|value| (scope, value))
                    });
                    if resolved.is_some_and(|(_, value)| value.is_null()) {
                        continue;
                    }
                    values.push(EffectiveFieldValue {
                        node_id: id.clone(),
                        node_type: node_type.clone(),
                        field: field.clone(),
                        bucket: resolved.map(|(scope, _)| scope.clone()),
                        value: resolved.map(|(_, value)| value.clone()),
                    });
                }
            }
        }

        Ok(values)
    }

    /// Atomically update a batch of nodes in a single transaction.
    ///
    /// **OCC contract:** This is an intentional last-write-wins fast-path for trusted internal
    /// callers (e.g. AI skill pipelines, markdown import). It does NOT perform version-checked
    /// OCC. Callers that need conflict detection should use `update_node` (the single-node path)
    /// in a loop or use the daemon `update_nodes_batch` RPC which threads per-node versions.
    ///
    /// **TOCTOU note:** All fields are written without a pre-read. Unspecified fields
    /// (`None`) are preserved via SQL `COALESCE` — the entire read-modify-write is one
    /// atomic SQL statement per node inside the transaction with no pool reads escaping
    /// the tx.
    ///
    /// **`properties` semantics:** `Some(value)` **replaces** the existing JSON object
    /// entirely (unlike `update_node`, which merges key-by-key). `None` keeps the existing
    /// value unchanged.
    ///
    /// **`title` semantics:** `Some(Some("text"))` sets a new title; `Some(None)` clears
    /// it to NULL; `None` leaves the existing title unchanged.
    ///
    /// Returns an error (and rolls back) if any node id is not found.
    pub async fn bulk_update(&self, updates: Vec<(String, NodeUpdate)>) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let scope = self.approval_scope();
        self.with_transaction(move |tx| {
            Box::pin(async move {
                // The remote-tool approval of each node ends as its write is
                // made, under the guard: by the type it had (a schema retyped
                // away takes every record of the database) and the type it is
                // given.
                let ids: Vec<String> = updates.iter().map(|(id, _)| id.clone()).collect();
                let before = Self::stored_types_in_tx(tx, &ids).await?;
                Self::bulk_update_in_tx(tx, updates).await?;
                let after = Self::stored_types_in_tx(tx, &ids).await?;
                for (id, written) in &after {
                    Self::end_tool_approval_in(
                        &scope,
                        id,
                        before.get(id).map(String::as_str),
                        written,
                    );
                }
                Ok(())
            })
        })
        .await
    }

    /// The type stored for each of `ids` that exists, in the caller's `tx`.
    async fn stored_types_in_tx(
        tx: &Tx<'_>,
        ids: &[String],
    ) -> Result<std::collections::HashMap<String, String>> {
        const ID_CHUNK: usize = 900;
        let mut types = std::collections::HashMap::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{i}")).collect();
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            let mut rows = tx
                .conn()
                .query(
                    &format!(
                        "SELECT id, node_type FROM node WHERE id IN ({})",
                        placeholders.join(", ")
                    ),
                    params,
                )
                .await
                .context("Failed to read the stored node types")?;
            while let Some(row) = rows.next().await? {
                types.insert(row.get::<String>(0)?, row.get::<String>(1)?);
            }
        }
        Ok(types)
    }

    /// Delete the rows named by `ids` that exist, with the comments on them
    /// and their replies, in the caller's `tx`, and
    /// return each deleted node's `(id, node_type)`, each after the node it
    /// hangs off (see `nodes_parent_first_on`), so the caller can buffer its
    /// `Deleted` events in that order. Does not notify, like every `_in_tx` store method.
    pub(crate) async fn delete_nodes_in_tx(
        tx: &Tx<'_>,
        ids: &[String],
    ) -> Result<Vec<(String, String)>> {
        // The comments on the nodes and their replies go with them.
        let mut ids = ids.to_vec();
        ids.extend(comment_threads_of(tx.conn(), &ids).await?);
        let deleted = nodes_parent_first_on(tx.conn(), &ids)
            .await
            .context("Failed to read nodes to delete")?;
        delete_ids_on(tx.conn(), &ids)
            .await
            .context("Failed to delete nodes in transaction")?;
        Ok(deleted
            .into_iter()
            .map(|node| (node.id, node.node_type))
            .collect())
    }

    /// `_in_tx` twin of [`Self::bulk_update`] (ADR-069 §1a): the same
    /// statements against the caller's `tx`, so `NodeService::bulk_update`
    /// can run invariant-rule dispatch in the transaction that holds the
    /// batch. Does not notify, like every `_in_tx` store method.
    pub(crate) async fn bulk_update_in_tx(
        tx: &Tx<'_>,
        updates: Vec<(String, NodeUpdate)>,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }

        const MAX_BATCH_SIZE: usize = 1000;
        if updates.len() > MAX_BATCH_SIZE {
            return Err(anyhow::anyhow!(
                "Bulk update batch size ({}) exceeds maximum ({})",
                updates.len(),
                MAX_BATCH_SIZE
            ));
        }

        let now = Utc::now().to_rfc3339();
        let tx = tx.conn();

        for (id, update) in &updates {
            if let Some(ref status) = update.lifecycle_status {
                Self::validate_lifecycle_status(status)?;
            }

            let props_json = update
                .properties
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .context("Failed to serialize properties in bulk update")?;

            // All five NodeUpdate fields are covered. COALESCE preserves the existing
            // column value when the caller passes None, closing the TOCTOU window with
            // no pre-read escaping the transaction.
            let affected = tx
                .execute(
                    "UPDATE node SET \
                    content          = COALESCE(?1, content), \
                    node_type        = COALESCE(?2, node_type), \
                    properties       = COALESCE(?3, properties), \
                    lifecycle_status = COALESCE(?4, lifecycle_status), \
                    version          = version + 1, \
                    modified_at      = ?5 \
                WHERE id = ?6",
                    libsql::params![
                        update.content.clone(),
                        update.node_type.clone(),
                        props_json,
                        update.lifecycle_status.clone(),
                        now.clone(),
                        id.clone()
                    ],
                )
                .await
                .context("Failed to update node in bulk update")?;

            if affected == 0 {
                return Err(anyhow::anyhow!("Node not found: {}", id));
            }
            Self::leave_vector_index_if_archiving(tx, id, update.lifecycle_status.as_deref())
                .await?;

            // `title` uses Option<Option<String>>: Some(Some(t)) sets, Some(None) clears
            // to NULL, None skips. COALESCE can't express "write NULL intentionally", so
            // we handle title with a separate statement only when the caller touches it.
            if let Some(title) = &update.title {
                tx.execute(
                    "UPDATE node SET title = ?1 WHERE id = ?2",
                    libsql::params![title.clone(), id.clone()],
                )
                .await
                .context("Failed to update title in bulk update")?;
            }
        }

        Ok(())
    }

    /// Insert a batch of nodes (and optional parent→child relationships) in a single transaction.
    ///
    /// **Partial-failure contract:** All inserts occur inside one transaction. Any error
    /// (duplicate id, constraint violation, serialization failure) triggers an early `?`-return,
    /// which drops `tx` without calling `commit()` — the entire batch is rolled back atomically.
    /// Callers never observe a partial write.
    ///
    /// **Validation note:** every row's `node_type` is checked against the schema rows
    /// read through `tx` itself, so the check sees exactly the schemas this insert
    /// commits alongside.
    pub async fn bulk_create_hierarchy(&self, nodes: Vec<BulkNodeRow>) -> Result<Vec<String>> {
        if nodes.is_empty() {
            return Ok(Vec::new());
        }

        let now = Utc::now().to_rfc3339();
        let db = self.write().await;
        let tx = db
            .transaction()
            .await
            .context("Failed to begin bulk hierarchy transaction")?;

        Self::validate_node_types(&tx, nodes.iter().map(|row| row.1.as_str())).await?;
        Self::assert_bulk_rows_allowed(&tx, &nodes).await?;

        for (id, node_type, content, parent_id, order, properties, title) in &nodes {
            let properties = if properties.is_null() {
                serde_json::json!({})
            } else {
                properties.clone()
            };
            let props_json =
                serde_json::to_string(&properties).context("Failed to serialize properties")?;

            tx.execute(
                "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', 1, ?6, ?7)",
                libsql::params![id.clone(), node_type.clone(), content.clone(), props_json, title.clone(), now.clone(), now.clone()],
            ).await.context("Failed to insert node in bulk hierarchy")?;

            if let Some(parent) = parent_id {
                let rel_id = uuid::Uuid::new_v4().to_string();
                let rel_props = serde_json::json!({"order": order}).to_string();
                tx.execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
                    libsql::params![rel_id, parent.clone(), id.clone(), rel_props, now.clone(), now.clone()],
                ).await.context("Failed to insert relationship in bulk hierarchy")?;
            }
        }

        tx.commit()
            .await
            .context("Failed to commit bulk hierarchy")?;
        // Release the writer before the notify loop — it reads and fans out
        // events, and must not keep other writers queued while it does.
        drop(db);

        let ids: Vec<String> = nodes.into_iter().map(|(id, ..)| id).collect();

        // `_in_tx` twin below reuses this same insert logic against the
        // caller's transaction — see its own doc comment.

        // Notify for each created node
        for id in &ids {
            if let Ok(Some(node)) = self.get_node(id).await {
                self.notify(StoreChange {
                    operation: StoreOperation::Created,
                    node,
                    source: None,
                    previous_node: None,
                    playbook_context: None,
                    write_context: WriteContext::default(),
                });
            }
        }

        Ok(ids)
    }

    /// `_in_tx` twin of [`Self::bulk_create_hierarchy`] (ADR-069 §1a/S3).
    /// Identical insert logic, run against the caller's `tx` instead of
    /// opening its own — this is what lets `handle_create_schema`'s
    /// description-subtree creation (via `create_description_subtree`,
    /// which calls this) land in the same transaction as the schema node
    /// and its relationship declarations. Returns the ids without
    /// notifying; the caller buffers the equivalent `Created` events.
    pub(crate) async fn bulk_create_hierarchy_in_tx(
        &self,
        tx: &Tx<'_>,
        nodes: Vec<BulkNodeRow>,
    ) -> Result<Vec<String>> {
        if nodes.is_empty() {
            return Ok(Vec::new());
        }

        let now = Utc::now().to_rfc3339();

        Self::validate_node_types(tx.conn(), nodes.iter().map(|row| row.1.as_str())).await?;
        Self::assert_bulk_rows_allowed(tx.conn(), &nodes).await?;

        for (id, node_type, content, parent_id, order, properties, title) in &nodes {
            let properties = if properties.is_null() {
                serde_json::json!({})
            } else {
                properties.clone()
            };
            let props_json =
                serde_json::to_string(&properties).context("Failed to serialize properties")?;

            tx.conn().execute(
                "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', 1, ?6, ?7)",
                libsql::params![id.clone(), node_type.clone(), content.clone(), props_json, title.clone(), now.clone(), now.clone()],
            ).await.context("Failed to insert node in bulk hierarchy")?;

            if let Some(parent) = parent_id {
                let rel_id = uuid::Uuid::new_v4().to_string();
                let rel_props = serde_json::json!({"order": order}).to_string();
                tx.conn().execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, ?5, ?6)",
                    libsql::params![rel_id, parent.clone(), id.clone(), rel_props, now.clone(), now.clone()],
                ).await.context("Failed to insert relationship in bulk hierarchy")?;
            }
        }

        Ok(nodes.into_iter().map(|(id, ..)| id).collect())
    }

    /// Fetch a schema: the node row, filled with the `relationships` and the
    /// `extends` parent its declaration edges hold. This is the one place a
    /// single `SchemaNode` is built, so no reader needs to know that
    /// declarations aren't stored in `properties`.
    pub async fn get_schema_node(&self, id: &str) -> Result<Option<crate::models::SchemaNode>> {
        // Drain and drop the cursor before `get_schema_declarations` checks out a
        // second reader connection — see `ReadRows` in `connections.rs`.
        let node = {
            let mut rows = self
                .read()
                .await?
                .query(
                    &format!(
                        "SELECT * FROM node WHERE id = ?1 AND {} LIMIT 1",
                        crate::db::schema::is_exactly_sql(
                            "node_type",
                            crate::models::CoreNodeType::Schema
                        )
                    ),
                    libsql::params![id.to_string()],
                )
                .await
                .context("Failed to query schema node")?;
            match rows.next().await? {
                Some(row) => Self::row_to_node(&row)?,
                None => return Ok(None),
            }
        };

        let declarations = self.get_schema_declarations(id).await?;
        match crate::models::schema_node::from_storage(node, declarations) {
            Ok(schema) => Ok(Some(schema)),
            Err(e) => {
                tracing::warn!("Failed to parse schema node '{}': {}", id, e);
                Ok(None)
            }
        }
    }

    /// All schemas, each filled from its declaration edges (one batched
    /// query — no per-schema round trip).
    pub async fn get_all_schemas(&self) -> Result<Vec<crate::models::SchemaNode>> {
        let conn = self.read().await?;
        Self::schemas_on(conn.connection()).await
    }

    /// All schemas on `conn`, each filled from its declaration edges. Reads
    /// only, so it also serves a database being checked before it is opened
    /// for writing. A schema node this build cannot read is skipped.
    pub(crate) async fn schemas_on(
        conn: &libsql::Connection,
    ) -> Result<Vec<crate::models::SchemaNode>> {
        let mut nodes = Vec::new();
        {
            let mut rows = conn
                .query(
                    &format!(
                        "SELECT * FROM node WHERE {} ORDER BY id",
                        crate::db::schema::is_exactly_sql(
                            "node_type",
                            crate::models::CoreNodeType::Schema
                        )
                    ),
                    (),
                )
                .await
                .context("Failed to query all schema nodes")?;

            while let Some(row) = rows.next().await? {
                nodes.push(Self::row_to_node(&row)?);
            }
        }

        let mut declarations = Self::schema_declarations_on(conn).await?;
        let mut schemas = Vec::with_capacity(nodes.len());
        for node in nodes {
            let own = declarations.remove(&node.id).unwrap_or_default();
            match crate::models::schema_node::from_storage(node, own) {
                Ok(schema) => schemas.push(schema),
                Err(e) => tracing::warn!("Skipping invalid schema node: {}", e),
            }
        }
        Ok(schemas)
    }

    pub async fn count_nodes_by_type(&self, node_type: &str) -> Result<i64> {
        let mut rows = self
            .read()
            .await?
            .query(
                &format!(
                    "SELECT COUNT(*) FROM node WHERE node_type = ?1{}",
                    Self::and_default_query_conditions("", false)
                ),
                libsql::params![node_type.to_string()],
            )
            .await
            .context("Failed to count nodes by type")?;
        let row = rows
            .next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("No result for count"))?;
        Ok(row.get::<i64>(0).unwrap_or(0))
    }

    /// Execute a caller-built SELECT and collect the first column as node ids.
    ///
    /// `params` binds the statement's `?N` placeholders positionally. The only
    /// caller is `QueryService`, which assembles the SQL from a validated query
    /// definition and routes every filter value through this parameter list —
    /// the SQL text itself carries no caller-supplied values.
    ///
    /// `pub(crate)` for the same reason as [`Self::count_nodes_raw`], whose
    /// contract this now shares exactly: the caller still assembles the SQL
    /// text, so identifier positions remain its obligation, and a method that
    /// trusts its caller that far should be reachable only from callers this
    /// crate can audit.
    pub(crate) async fn query_node_ids_raw(
        &self,
        sql: &str,
        params: Vec<libsql::Value>,
    ) -> Result<Vec<String>> {
        let mut rows = self
            .read()
            .await?
            .query(sql, params)
            .await
            .context("Failed to execute node query")?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            if let Ok(id) = row.get::<String>(0) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Run a caller-built `SELECT COUNT(*) ...` and return the scalar — the
    /// counting counterpart to [`Self::query_node_ids_raw`].
    ///
    /// Same contract as that method: `params` binds the statement's `?N`
    /// placeholders positionally, and the SQL text carries no caller-supplied
    /// values. `QueryService` is the only caller, and it builds both statements
    /// from one WHERE clause, so the count cannot treat a value differently from
    /// the select.
    ///
    /// `pub(crate)` rather than `pub` because the SQL text is still assembled by
    /// the caller, which must keep identifier positions allowlisted — binding
    /// covers values, not identifiers. Restricting the method keeps that
    /// remaining obligation to callers this crate can audit.
    pub(crate) async fn count_nodes_raw(
        &self,
        sql: &str,
        params: Vec<libsql::Value>,
    ) -> Result<i64> {
        self.count_from_sql(sql, params).await
    }

    /// Find an active node of `node_type` whose namespaced `field` property equals
    /// `value`, excluding `exclude_id` (used to ignore self on update).
    ///
    /// This backs a uniqueness *suggestion*, not a constraint: callers use it to
    /// surface a likely-duplicate to the user, never to reject a write. Scope is
    /// per-database (ADR-053) — two offline devices can each validly hold the same
    /// value, so email and similar fields are treated as claims, not identity keys.
    ///
    /// The query is bound to `node_type` so it rides the `idx_node_type` index and
    /// filters to participating nodes, so an archived duplicate is not reported. `bucket` is separate from `node_type`: it names which
    /// namespace `properties` stores `field`'s value under —
    /// `properties.$.<bucket>.<field>`. The two coincide for a field directly
    /// declared on `node_type`'s own schema, but for a field inherited from an
    /// `extends` ancestor (ADR-078) the value is bucketed under that ancestor's
    /// schema id instead (`NodeService::bucket_properties_by_owner`), so a caller
    /// resolving a field through the extends chain must pass that owning schema
    /// id as `bucket` — passing `node_type` there would silently never match an
    /// inherited field's value. When `case_insensitive` is set, both sides are
    /// folded with `LOWER`. The caller is responsible for skipping empty/whitespace
    /// values.
    pub async fn find_conflicting_unique(
        &self,
        node_type: &str,
        bucket: &str,
        field: &str,
        value: &str,
        exclude_id: Option<&str>,
        case_insensitive: bool,
    ) -> Result<Option<String>> {
        let Some((lhs, _, needle)) = Self::unique_value_expr(
            "find_conflicting_unique",
            node_type,
            bucket,
            field,
            case_insensitive,
            value,
        ) else {
            return Ok(None);
        };

        // An absent exclude_id compares against the empty string, which no node id
        // equals, so nothing is excluded.
        let exclude = exclude_id.unwrap_or("").to_string();

        let sql = format!(
            "SELECT id FROM node WHERE node_type = ?1 AND {} = ?2 AND id != ?3 \
             AND {} LIMIT 1",
            lhs,
            crate::governance::participates_sql("")
        );

        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![node_type.to_string(), needle, exclude],
            )
            .await
            .context("Failed to search for conflicting unique value")?;

        if let Some(row) = rows.next().await? {
            let id: String = row.get(0)?;
            Ok(Some(id))
        } else {
            Ok(None)
        }
    }

    /// The SQL expression that reads a unique field's value, shared by every
    /// query that compares one (`find_conflicting_unique` and the sweep's
    /// grouping scan) so they cannot disagree. `None` when an identifier is
    /// not safe to interpolate, which callers treat as "no collision".
    ///
    /// Returns the (possibly `LOWER`-folded) comparison expression, the path
    /// to test `json_type` against, and `value` folded to match.
    fn unique_value_expr(
        caller: &str,
        node_type: &str,
        bucket: &str,
        field: &str,
        case_insensitive: bool,
        value: &str,
    ) -> Option<(String, String, String)> {
        // `node_type`/`bucket`/`field` are interpolated into the SQL text below
        // (SQLite has no bind-parameter form for identifiers/JSON-path segments).
        // Every current call path reaches here only after `validate_schema_field_name`
        // (behaviors/mod.rs) has already constrained a persisted field name to
        // this exact grammar, and `SqliteStore::validate_node_type` allow-lists
        // `node_type`/`bucket` outright — so this is defense-in-depth, not the only
        // line of defense. It is still real defense: this method is `pub` and could
        // gain a less-guarded caller later, so it re-validates rather than trust
        // an upstream check it cannot see from here.
        //
        // The grammar mirrors `validate_schema_field_name`: a field name is
        // Unicode-alphanumeric or `_`, whichever list declares it (a custom
        // field is stored under its bare name, ADR-112). A narrower check
        // would leave a legitimately declared field invisible to its own
        // `unique` rule.
        fn is_safe_segment(s: &str) -> bool {
            !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
        }
        // `node_type`/`bucket` are schema ids (e.g. `person`), or a UUID-shaped
        // extension-schema id, hence `-` is allowed here only).
        fn is_safe_node_type(s: &str) -> bool {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        }
        fn is_safe_field(s: &str) -> bool {
            is_safe_segment(s)
        }
        if !is_safe_node_type(node_type) || !is_safe_node_type(bucket) || !is_safe_field(field) {
            tracing::warn!(
                node_type,
                bucket,
                field,
                "{caller}: rejected a non-identifier node_type/bucket/field \
                 rather than build unsafe SQL from it; treating as no-conflict"
            );
            return None;
        }

        let path = crate::db::json_path::bucket_field_path(bucket, field);
        let extract = format!("json_extract(properties, '{path}')");
        let (lhs, needle) = if case_insensitive {
            // SQLite LOWER() folds ASCII only, so the bound value is folded the
            // same way.
            (format!("LOWER({extract})"), value.to_ascii_lowercase())
        } else {
            (extract, value.to_string())
        };
        Some((lhs, path, needle))
    }

    /// Distinct node types that have at least one participating node.
    pub async fn participating_node_types(&self) -> Result<Vec<String>> {
        let mut rows = self
            .read()
            .await?
            .query(
                &format!(
                    "SELECT DISTINCT node_type FROM node WHERE {}",
                    crate::governance::participates_sql("")
                ),
                (),
            )
            .await
            .context("Failed to list participating node types")?;
        let mut types = Vec::new();
        while let Some(row) = rows.next().await? {
            types.push(row.get::<String>(0)?);
        }
        Ok(types)
    }

    /// One chunk of the values that more than one participating node of
    /// `node_type` holds in a `unique` string field, in ascending order after
    /// `after` (keyset paging, so a chunk never re-reads earlier ones). Values
    /// are folded when the field is case-insensitive. Uses the same expression
    /// and participation rule as `find_conflicting_unique`.
    pub async fn unique_value_duplicates(
        &self,
        node_type: &str,
        bucket: &str,
        field: &str,
        case_insensitive: bool,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<String>> {
        let Some((lhs, path, _)) = Self::unique_value_expr(
            "unique_value_duplicates",
            node_type,
            bucket,
            field,
            case_insensitive,
            "",
        ) else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT {lhs} AS v FROM node WHERE node_type = ?1 AND {} \
             AND json_type(properties, '{path}') = 'text' AND v > ?2 \
             GROUP BY v HAVING COUNT(*) > 1 ORDER BY v LIMIT ?3",
            crate::governance::participates_sql("")
        );
        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![
                    node_type.to_string(),
                    after.unwrap_or("").to_string(),
                    i64::from(limit)
                ],
            )
            .await
            .context("Failed to list duplicated unique values")?;
        let mut values = Vec::new();
        while let Some(row) = rows.next().await? {
            values.push(row.get::<String>(0)?);
        }
        Ok(values)
    }

    /// Ids of up to `limit` participating nodes of `node_type` whose unique
    /// field holds `value` (already folded for a case-insensitive field), in id
    /// order.
    pub async fn ids_with_unique_value(
        &self,
        node_type: &str,
        bucket: &str,
        field: &str,
        case_insensitive: bool,
        value: &str,
        limit: u32,
    ) -> Result<Vec<String>> {
        let Some((lhs, _, needle)) = Self::unique_value_expr(
            "ids_with_unique_value",
            node_type,
            bucket,
            field,
            case_insensitive,
            value,
        ) else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT id FROM node WHERE node_type = ?1 AND {lhs} = ?2 AND {} \
             ORDER BY id LIMIT ?3",
            crate::governance::participates_sql("")
        );
        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![node_type.to_string(), needle, i64::from(limit)],
            )
            .await
            .context("Failed to list nodes holding a unique value")?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get::<String>(0)?);
        }
        Ok(ids)
    }

    /// One chunk of the case-folded titles that more than one participating
    /// collection holds, ascending after `after`. Same lookup shape and
    /// participation rule as `get_collection_by_name`.
    pub async fn duplicated_collection_titles(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT LOWER(title) AS t FROM node WHERE {} AND {} AND title IS NOT NULL \
             AND LOWER(title) > ?1 GROUP BY t HAVING COUNT(*) > 1 ORDER BY t LIMIT ?2",
            crate::db::schema::is_a_sql("node_type", &[crate::models::CoreNodeType::Collection]),
            crate::governance::participates_sql("")
        );
        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![after.unwrap_or("").to_string(), i64::from(limit)],
            )
            .await
            .context("Failed to list duplicated collection titles")?;
        let mut titles = Vec::new();
        while let Some(row) = rows.next().await? {
            titles.push(row.get::<String>(0)?);
        }
        Ok(titles)
    }

    /// Ids of up to `limit` participating collections whose case-folded title is
    /// `lower_title`, in id order.
    pub async fn collection_ids_with_title(
        &self,
        lower_title: &str,
        limit: u32,
    ) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT id FROM node WHERE {} AND {} AND LOWER(title) = ?1 ORDER BY id LIMIT ?2",
            crate::db::schema::is_a_sql("node_type", &[crate::models::CoreNodeType::Collection]),
            crate::governance::participates_sql("")
        );
        let mut rows = self
            .read()
            .await?
            .query(
                &sql,
                libsql::params![lower_title.to_string(), i64::from(limit)],
            )
            .await
            .context("Failed to list collections with a title")?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get::<String>(0)?);
        }
        Ok(ids)
    }

    /// Resolve entity names in `message` to nodes, via the `node_title_fts`
    /// index over `node.title`.
    ///
    /// This answers "which node IS X?" — every row in that index is a
    /// nameable thing and its indexed text is that thing's own name. It reads
    /// the same index as `bm25_search_titles` (general search's keyword half)
    /// but selects tokens differently, since its input is a whole chat message
    /// rather than a search query — see below.
    ///
    /// Ranked by FTS5 `rank` (bm25), best first, capped at `limit`. Returns
    /// every match rather than only unambiguous ones: a name resolving to two
    /// nodes of different types is the case the caller most needs to see, so
    /// discarding it would make the mechanism silent exactly when it matters.
    /// Ambiguity is the caller's to render, not this layer's to suppress.
    ///
    /// Archived nodes are excluded — resolving a name to a node the user has
    /// archived would reintroduce it into the turn as if it were live.
    ///
    /// Schema and date nodes are excluded too, though both are titled so
    /// general search can find them. A schema's title is its type name
    /// ("Task", "Ordered List"), and a type is not an entity: "add it to the
    /// list" must not resolve to the Ordered List schema — the agent reaches
    /// schemas through schema retrieval instead. A date's title is its ISO
    /// content, which tokenizes to bare numbers (`2026`, `09`, `23`), so any
    /// message carrying a number would otherwise resolve to date pages.
    ///
    /// Tool nodes are excluded for the reason schemas are. A tool's title is
    /// its function name (`create_node`), which tokenizes to the verb and
    /// noun of an ordinary request, and a tool is something the agent calls,
    /// not a record the user names. In a workspace with nothing else to
    /// match, "create a new task called …" resolved to the `create_node`,
    /// `create_schema` and `create_relationship` tool nodes; the turn was
    /// told their ids were the entities it mentioned, and it wrote the
    /// task's title onto the `create_node` tool node with `update_node`.
    pub async fn resolve_entities_by_title(
        &self,
        message: &str,
        limit: i64,
    ) -> Result<Vec<ResolvedEntity>> {
        let tokens = select_entity_tokens(message);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let found = self.title_search(&tokens, limit).await?;

        // A record-type word ("task", "spec") names a kind, not a record, so a
        // title that shares only such words with the message is not mentioned
        // by it. A title made wholly of type words ("Project spec") is the
        // exception: those words are its name.
        let name_tokens: Vec<String> = tokens
            .iter()
            .filter(|t| !is_record_type_word(t))
            .cloned()
            .collect();
        if name_tokens.len() == tokens.len() {
            return Ok(found);
        }
        let named: std::collections::HashSet<String> = if name_tokens.is_empty() {
            Default::default()
        } else {
            self.title_search(&name_tokens, limit)
                .await?
                .into_iter()
                .map(|e| e.id)
                .collect()
        };
        Ok(found
            .into_iter()
            .filter(|e| {
                named.contains(&e.id)
                    || e.title
                        .split(|c: char| !c.is_alphanumeric())
                        .filter(|w| !w.is_empty())
                        .all(is_record_type_word)
            })
            .collect())
    }

    /// The index lookup behind [`Self::resolve_entities_by_title`]: titles
    /// sharing any of `tokens`, best first.
    async fn title_search(&self, tokens: &[String], limit: i64) -> Result<Vec<ResolvedEntity>> {
        // `OR` rather than `AND`: "the Northwind deal" should still reach a
        // node titled "Northwind Trading" on the one token they share. bm25
        // ranking is what separates a two-token match from a one-token one,
        // so recall here is traded for ranking rather than for noise.
        let fts_query = tokens
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR ");

        let sql = format!(
            "SELECT n.id, n.title, n.node_type, bm25(node_title_fts) AS score \
             FROM node_title_fts f \
             JOIN node n ON n.id = f.id \
             WHERE node_title_fts MATCH ?1 AND {} \
             AND {} \
             ORDER BY rank LIMIT {}",
            crate::governance::participates_sql("n"),
            crate::db::schema::is_not_a_sql(
                "n.node_type",
                &[
                    crate::models::CoreNodeType::Schema,
                    crate::models::CoreNodeType::Date,
                    crate::models::CoreNodeType::Tool
                ]
            ),
            limit
        );

        let mut rows = self
            .read()
            .await?
            .query(&sql, libsql::params![fts_query])
            .await
            .context("Failed to execute entity title search")?;

        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(ResolvedEntity {
                id: row.get(0)?,
                title: row.get(1)?,
                node_type: row.get(2)?,
                // FTS5 bm25() returns a NEGATIVE score, more negative = better.
                // Kept as-is rather than negated so `ORDER BY rank` and this
                // number agree about direction; the cutoff that reads it is
                // expressed in the same sign.
                score: row.get(3)?,
            });
        }
        Ok(out)
    }
}

/// What `select_entity_tokens` keeps, asserted at the token level. The
/// database tests in `entity_resolution_test.rs` cannot tell a whole name from
/// a truncated one — the query ORs its tokens, so "Riverside" alone still
/// reaches "Riverside Hall" — which is why the cap's measured support is
/// pinned here.
#[cfg(test)]
mod entity_token_selection_tests {
    use super::select_entity_tokens;

    fn keeps(message: &str, names: &[&str]) {
        let got = select_entity_tokens(message);
        for name in names {
            for token in name.split_whitespace() {
                assert!(
                    got.contains(&token.to_lowercase()),
                    "{name:?} must be kept whole from {message:?}; selected {got:?}"
                );
            }
        }
    }

    #[test]
    fn one_name_among_lowercase_filler() {
        keeps(
            "Add Northwind Trading to the companies we sell to",
            &["Northwind Trading"],
        );
    }

    /// The case the cap is sized for: two names in one message both fit
    /// whole, so a cap or stop-word change that drops the second fails here.
    #[test]
    fn two_names_are_both_kept_whole() {
        keeps(
            "Link Northwind Trading to the Riverside Hall event",
            &["Northwind Trading", "Riverside Hall"],
        );
        keeps(
            "Please could you connect Northwind Trading with the Riverside Hall \
             booking for next month",
            &["Northwind Trading", "Riverside Hall"],
        );
        keeps(
            "move Northwind Trading under Contoso Holdings",
            &["Northwind Trading", "Contoso Holdings"],
        );
    }

    /// Three two-token names fill the cap exactly. The sentence-opening "Link"
    /// must not take a slot, or Riverside Hall's second token is the one cut.
    #[test]
    fn three_two_token_names_are_all_kept_whole() {
        let message = "Link Northwind Trading and Contoso Ltd to the Riverside Hall event";
        keeps(
            message,
            &["Northwind Trading", "Contoso Ltd", "Riverside Hall"],
        );
        assert_eq!(
            select_entity_tokens(message),
            [
                "northwind",
                "trading",
                "contoso",
                "ltd",
                "riverside",
                "hall"
            ],
            "the whole budget goes to the three names, none to the opening verb"
        );
    }

    #[test]
    fn a_three_token_name_and_a_two_token_name_fit() {
        keeps(
            "Link Acme Holdings International to Riverside Hall",
            &["Acme Holdings International", "Riverside Hall"],
        );
    }

    /// Demoting a sentence-initial capital must not lose a name that opens
    /// the message: the demoted word is refilled first, being first in order.
    #[test]
    fn a_name_opening_the_message_is_kept_whole() {
        keeps(
            "Northwind Trading should be linked to Contoso Ltd and Riverside Hall",
            &["Northwind Trading", "Contoso Ltd", "Riverside Hall"],
        );
    }

    /// Adjacent names separated only by a comma are two runs. Merged into one
    /// five-token run, "Acme Holdings International, Contoso Ltd" would not
    /// fit beside Riverside Hall, be skipped, and have Acme's name truncated
    /// into the leftover budget.
    #[test]
    fn a_comma_separates_names() {
        keeps(
            "Book Riverside Hall and Acme Holdings International, Contoso Ltd for Fabrikam Inc",
            &["Riverside Hall", "Acme Holdings International"],
        );
    }

    #[test]
    fn a_name_late_in_a_long_message_is_kept() {
        keeps(
            "set up new type places hold events booking capacity roster venue \
             schedule then add Northwind Trading",
            &["Northwind Trading"],
        );
    }

    /// Past the budget, the accepted limit: names that fit stay whole, in
    /// message order, and the leftover goes to a partial of the next.
    #[test]
    fn over_budget_keeps_leading_names_whole_and_truncates_the_next() {
        let message = "Link Northwind Trading, Contoso Ltd, Fabrikam Inc and Riverside Hall";
        assert_eq!(
            select_entity_tokens(message),
            ["northwind", "trading", "contoso", "ltd", "fabrikam", "inc"],
            "the fourth name is the documented limit"
        );

        let message = "Link Acme Holdings International and Contoso Ltd to Riverside Hall";
        keeps(message, &["Acme Holdings International", "Contoso Ltd"]);
        assert!(
            select_entity_tokens(message).contains(&"riverside".to_string()),
            "the name that does not fit gets the leftover budget"
        );
    }

    /// A run too long for the remaining budget is skipped whole, so a shorter
    /// name after it is kept whole rather than the long run being truncated
    /// into the budget. This is what rescues the Title Case example.
    #[test]
    fn a_run_too_long_to_fit_does_not_crowd_out_a_later_name() {
        keeps(
            "Could You Kindly Update The Customer Record And Billing Address For Northwind Trading",
            &["Northwind Trading"],
        );
    }

    /// KNOWN RESIDUAL — see `select_entity_tokens`. If a change keeps the
    /// whole name here, invert this: that is an improvement.
    #[test]
    fn title_case_filler_in_short_runs_still_truncates_the_name() {
        assert_eq!(
            select_entity_tokens(
                "Could You Update The Customer Record For The Billing Team At Northwind Trading"
            ),
            [
                "update",
                "customer",
                "record",
                "billing",
                "team",
                "northwind"
            ]
        );
    }

    #[test]
    fn a_message_without_capitals_falls_back_to_message_order() {
        assert_eq!(
            select_entity_tokens(
                "what's happening with the northwind deal and the contoso renewal today"
            ),
            ["what's", "happening", "northwind", "deal", "and", "contoso"]
        );
    }

    #[test]
    fn stop_words_alone_select_nothing() {
        assert!(select_entity_tokens("what is the to of in on").is_empty());
    }
}

#[cfg(test)]
mod comment_thread_plan_tests {
    use super::*;
    use tempfile::TempDir;

    /// Every delete runs the comment-thread walk, so each recursive step must
    /// find its edges through the endpoint indexes (`idx_rel_out` for the
    /// comments on a node), never by scanning every edge of a type through
    /// `idx_rel_type`.
    #[tokio::test]
    async fn the_comment_thread_walk_does_not_scan_idx_rel_type() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
        let mut rows = store
            .read()
            .await?
            .query(
                &format!("EXPLAIN QUERY PLAN {}", comment_threads_sql()),
                libsql::params!["[\"x\"]".to_string()],
            )
            .await
            .context("Failed to run EXPLAIN QUERY PLAN")?;
        let mut detail = String::new();
        while let Some(row) = rows.next().await? {
            let d: String = row.get(3)?; // (id, parent, notused, detail)
            detail.push_str(&d);
            detail.push(' ');
        }
        assert!(
            detail.contains("idx_rel_out"),
            "the comments on a node must be found through idx_rel_out; plan was: {detail}"
        );
        assert!(
            !detail.contains("idx_rel_type"),
            "the comment-thread walk must not scan idx_rel_type; plan was: {detail}"
        );
        Ok(())
    }

    /// The edges a delete set is ordered by are found from each node of the
    /// set through `idx_rel_in`, by `in_node` and type: never by scanning
    /// every edge of a type through `idx_rel_type`, and never by probing every
    /// pair of ids through an index keyed on `out_node` as well, which makes
    /// a large delete quadratic.
    #[tokio::test]
    async fn the_delete_set_edges_do_not_scan_idx_rel_type() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
        let mut rows = store
            .read()
            .await?
            .query(
                &format!("EXPLAIN QUERY PLAN {}", delete_set_edges_sql()),
                libsql::params!["[\"x\"]".to_string()],
            )
            .await
            .context("Failed to run EXPLAIN QUERY PLAN")?;
        let mut detail = String::new();
        while let Some(row) = rows.next().await? {
            let d: String = row.get(3)?; // (id, parent, notused, detail)
            detail.push_str(&d);
            detail.push(' ');
        }
        assert!(
            !detail.contains("idx_rel_type"),
            "the delete-set edges must not scan idx_rel_type; plan was: {detail}"
        );
        assert!(
            !detail.contains("SCAN r "),
            "the delete-set edges must not scan the relationship table; plan was: {detail}"
        );
        // Each node's edges are found once by `in_node` and type; a key on
        // `out_node` too would probe every pair of ids.
        assert!(
            detail.contains("idx_rel_in (in_node=? AND relationship_type=?)"),
            "the delete-set edges must be found through idx_rel_in by in_node and type; plan was: {detail}"
        );
        assert!(
            !detail.contains("out_node=?"),
            "the delete-set edges must not search by out_node; plan was: {detail}"
        );
        Ok(())
    }

    /// A page's comments are read by walking its subtree, so each step must
    /// find a node's children through an index led by `in_node` and the
    /// comments on it through `idx_rel_out`, never by scanning every edge of
    /// a type.
    #[tokio::test]
    async fn the_comments_under_walk_does_not_scan_idx_rel_type() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
        let mut rows = store
            .read()
            .await?
            .query(
                &format!("EXPLAIN QUERY PLAN {}", comments_under_sql()),
                libsql::params!["x".to_string()],
            )
            .await
            .context("Failed to run EXPLAIN QUERY PLAN")?;
        let mut detail = String::new();
        while let Some(row) = rows.next().await? {
            let d: String = row.get(3)?; // (id, parent, notused, detail)
            detail.push_str(&d);
            detail.push(' ');
        }
        assert!(
            detail.contains("(in_node=?") && detail.contains("idx_rel_out"),
            "the walk must find children by in_node and comments through idx_rel_out; \
             plan was: {detail}"
        );
        assert!(
            !detail.contains("idx_rel_type"),
            "the comments-under walk must not scan idx_rel_type; plan was: {detail}"
        );
        Ok(())
    }

    /// A page's replies are read for all its comments at once, so each
    /// comment's replies must be found through `idx_rel_out`, never by
    /// scanning every `reply_to` edge.
    #[tokio::test]
    async fn the_replies_to_several_comments_do_not_scan_idx_rel_type() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
        let mut rows = store
            .read()
            .await?
            .query(
                &format!("EXPLAIN QUERY PLAN {}", replies_to_sql()),
                libsql::params!["[\"x\",\"y\"]".to_string(), crate::models::REPLY_TO],
            )
            .await
            .context("Failed to run EXPLAIN QUERY PLAN")?;
        let mut detail = String::new();
        while let Some(row) = rows.next().await? {
            let d: String = row.get(3)?; // (id, parent, notused, detail)
            detail.push_str(&d);
            detail.push(' ');
        }
        assert!(
            detail.contains("idx_rel_out"),
            "each comment's replies must be found through idx_rel_out; plan was: {detail}"
        );
        assert!(
            !detail.contains("idx_rel_type"),
            "the replies read must not scan idx_rel_type; plan was: {detail}"
        );
        Ok(())
    }

    /// Subtree reads run on every `skill list` and every document open, so both
    /// the seed and the recursive step must probe an index led by `in_node`,
    /// never scan every `has_child` edge via `idx_rel_type`.
    #[tokio::test]
    async fn subtree_and_cycle_walks_do_not_scan_idx_rel_type() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;

        let cases: &[(&str, &str, Vec<libsql::Value>, &str)] = &[
            (
                "SUBTREE_DESCENDANTS_TO_DEPTH_SQL",
                SUBTREE_DESCENDANTS_TO_DEPTH_SQL,
                vec![
                    libsql::Value::Text("[\"x\",\"y\"]".to_string()),
                    libsql::Value::Integer(100),
                ],
                "(in_node=?",
            ),
            (
                "HAS_CHILD_CYCLE_SQL",
                HAS_CHILD_CYCLE_SQL,
                vec![
                    libsql::Value::Text("x".to_string()),
                    libsql::Value::Text("y".to_string()),
                ],
                "(in_node=?",
            ),
            (
                "SUBTREE_DESCENDANTS_SQL",
                SUBTREE_DESCENDANTS_SQL,
                vec![libsql::Value::Text("x".to_string())],
                "(in_node=?",
            ),
            (
                "MEMBER_OF_CYCLE_SQL",
                MEMBER_OF_CYCLE_SQL,
                vec![
                    libsql::Value::Text("x".to_string()),
                    libsql::Value::Text("y".to_string()),
                ],
                "idx_rel_out",
            ),
        ];

        for (name, sql, params, expected_index) in cases {
            let mut rows = store
                .read()
                .await?
                .query(&format!("EXPLAIN QUERY PLAN {sql}"), params.clone())
                .await
                .with_context(|| format!("Failed to run EXPLAIN QUERY PLAN for {name}"))?;
            let mut detail = String::new();
            while let Some(row) = rows.next().await? {
                let d: String = row.get(3)?;
                detail.push_str(&d);
                detail.push(' ');
            }
            assert!(
                detail.contains(expected_index),
                "{name} must probe {expected_index}; plan was: {detail}"
            );
            assert!(
                !detail.contains("idx_rel_type"),
                "{name} must not scan idx_rel_type; plan was: {detail}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn get_subtrees_with_relationships_batches_multiple_roots_and_respects_depth(
    ) -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;

        let empty = store.get_subtrees_with_relationships(&[]).await?;
        assert!(empty.0.is_empty() && empty.1.is_empty());

        let r1 = Node::new_with_id(
            "r1".into(),
            "text".into(),
            "root 1".into(),
            serde_json::json!({}),
        );
        let c1 = Node::new_with_id(
            "c1".into(),
            "text".into(),
            "child 1".into(),
            serde_json::json!({}),
        );
        let g1 = Node::new_with_id(
            "g1".into(),
            "text".into(),
            "grandchild 1".into(),
            serde_json::json!({}),
        );
        let r2 = Node::new_with_id(
            "r2".into(),
            "text".into(),
            "root 2".into(),
            serde_json::json!({}),
        );
        let r3 = Node::new_with_id(
            "r3".into(),
            "text".into(),
            "root 3".into(),
            serde_json::json!({}),
        );
        let c3 = Node::new_with_id(
            "c3".into(),
            "text".into(),
            "child 3".into(),
            serde_json::json!({}),
        );
        for n in [r1, c1, g1, r2, r3, c3] {
            store.create_node(n, None, None).await?;
        }
        let order = serde_json::json!({ "order": 1.0 });
        store
            .create_generic_relationship("r1", "c1", "has_child", Some("child_of"), &order)
            .await?;
        store
            .create_generic_relationship("c1", "g1", "has_child", Some("child_of"), &order)
            .await?;
        store
            .create_generic_relationship("r3", "c3", "has_child", Some("child_of"), &order)
            .await?;

        // Full depth across multiple roots (including childless r2 and duplicate r1).
        let (nodes, rels) = store
            .get_subtrees_with_relationships(&["r1".into(), "r2".into(), "r3".into(), "r1".into()])
            .await?;
        let mut node_ids: Vec<String> = nodes.into_iter().map(|n| n.id).collect();
        node_ids.sort();
        assert_eq!(node_ids, vec!["c1", "c3", "g1", "r1", "r2", "r3"]);
        assert_eq!(rels.len(), 3);

        // Depth 1 excludes g1.
        let (shallow_nodes, _) = store
            .get_subtrees_with_relationships_to_depth(&["r1".into(), "r3".into()], 1)
            .await?;
        let mut shallow_ids: Vec<String> = shallow_nodes.into_iter().map(|n| n.id).collect();
        shallow_ids.sort();
        assert_eq!(shallow_ids, vec!["c1", "c3", "r1", "r3"]);

        // Depth 0 returns only the roots and no relationships.
        let (zero_nodes, zero_rels) = store
            .get_subtrees_with_relationships_to_depth(&["r1".into(), "r2".into()], 0)
            .await?;
        let mut zero_ids: Vec<String> = zero_nodes.into_iter().map(|n| n.id).collect();
        zero_ids.sort();
        assert_eq!(zero_ids, vec!["r1", "r2"]);
        assert!(zero_rels.is_empty());

        Ok(())
    }
}

#[cfg(test)]
mod find_conflicting_unique_tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    async fn bare_store() -> Result<(Arc<SqliteStore>, TempDir)> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = Arc::new(SqliteStore::new(db_path).await?);
        Ok((store, temp_dir))
    }

    /// Create a person with a namespaced email property and the given lifecycle
    /// status, returning its id.
    async fn make_person(
        store: &SqliteStore,
        email: &str,
        lifecycle_status: &str,
    ) -> Result<String> {
        let mut node = Node::new(
            "person".to_string(),
            email.to_string(),
            json!({ "person": { "email": email } }),
        );
        node.lifecycle_status = lifecycle_status.to_string();
        let id = node.id.clone();
        store.create_node(node, None, None).await?;
        Ok(id)
    }

    #[tokio::test]
    async fn exact_match_is_a_conflict() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let existing = make_person(&store, "a@x.com", "active").await?;

        let hit = store
            .find_conflicting_unique("person", "person", "email", "a@x.com", None, false)
            .await?;
        assert_eq!(hit, Some(existing));
        Ok(())
    }

    #[tokio::test]
    async fn case_insensitive_match_is_a_conflict() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let existing = make_person(&store, "a@x.com", "active").await?;

        // Different casing must still collide when case_insensitive is set.
        let hit = store
            .find_conflicting_unique("person", "person", "email", "A@x.com", None, true)
            .await?;
        assert_eq!(hit, Some(existing));

        // ...and must NOT collide under case-sensitive comparison.
        let miss = store
            .find_conflicting_unique("person", "person", "email", "A@x.com", None, false)
            .await?;
        assert_eq!(miss, None);
        Ok(())
    }

    #[tokio::test]
    async fn no_match_returns_none() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_person(&store, "a@x.com", "active").await?;

        let miss = store
            .find_conflicting_unique("person", "person", "email", "b@x.com", None, true)
            .await?;
        assert_eq!(miss, None);
        Ok(())
    }

    #[tokio::test]
    async fn excluding_self_returns_none() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let existing = make_person(&store, "a@x.com", "active").await?;

        // The only node with this value is excluded, so there is no conflict.
        let miss = store
            .find_conflicting_unique(
                "person",
                "person",
                "email",
                "a@x.com",
                Some(&existing),
                false,
            )
            .await?;
        assert_eq!(miss, None);
        Ok(())
    }

    #[tokio::test]
    async fn archived_duplicate_is_not_a_conflict() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_person(&store, "a@x.com", "archived").await?;

        // Only active nodes count toward uniqueness suggestions.
        let miss = store
            .find_conflicting_unique("person", "person", "email", "a@x.com", None, false)
            .await?;
        assert_eq!(miss, None);
        Ok(())
    }

    #[tokio::test]
    async fn different_node_type_is_not_matched() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_person(&store, "a@x.com", "active").await?;

        // The predicate is bound to node_type, so a query for a different type
        // never matches a person's value.
        let miss = store
            .find_conflicting_unique(
                "organization",
                "organization",
                "email",
                "a@x.com",
                None,
                false,
            )
            .await?;
        assert_eq!(miss, None);
        Ok(())
    }

    /// `node_type`/`field` are spliced into the SQL text (no bind-parameter form
    /// exists for a JSON-path segment), so a malicious identifier must be
    /// rejected rather than executed. This does not error — it degrades to "no
    /// conflict found", consistent with the suggest-don't-block contract (a
    /// malformed lookup should never surface as a hard failure to the caller).
    #[tokio::test]
    async fn malicious_field_identifier_is_rejected_not_executed() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_person(&store, "a@x.com", "active").await?;

        let attempt = store
            .find_conflicting_unique(
                "person",
                "person",
                "email') OR '1'='1", // would match everything if spliced unguarded
                "a@x.com",
                None,
                false,
            )
            .await?;
        assert_eq!(attempt, None, "a non-identifier field must never match");

        let attempt2 = store
            .find_conflicting_unique(
                "person'; DROP TABLE node; --",
                "person",
                "email",
                "a@x.com",
                None,
                false,
            )
            .await?;
        assert_eq!(
            attempt2, None,
            "a non-identifier node_type must never match"
        );

        // And the table must still be intact and queryable afterward.
        let sane = store
            .find_conflicting_unique("person", "person", "email", "a@x.com", None, false)
            .await?;
        assert!(
            sane.is_some(),
            "store must be unharmed by the rejected attempts"
        );
        Ok(())
    }

    /// A namespaced field name (`<namespace>:<bare>`) is exactly what ADR-063
    /// REQUIRES for any field added to a core type, and is what `unique` must
    /// support for the "declarable on schema-driven types" acceptance criterion
    /// to mean anything on a core type extension. The identifier guard must
    /// accept this shape, not just a bare name, or a legitimately-declared
    /// unique field is silently invisible to its own rule.
    #[tokio::test]
    async fn namespaced_field_name_is_accepted_and_matched() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let mut node = Node::new(
            "task".to_string(),
            "Employee record".to_string(),
            json!({ "task": { "employee_id": "E-42" } }),
        );
        node.lifecycle_status = "active".to_string();
        store.create_node(node, None, None).await?;

        let hit = store
            .find_conflicting_unique("task", "task", "employee_id", "E-42", None, false)
            .await?;
        assert!(
            hit.is_some(),
            "a namespaced field name must be usable, not silently rejected \
             as if it were a malicious identifier"
        );
        Ok(())
    }

    /// `bucket` is distinct from `node_type` precisely for a field inherited
    /// from an `extends` ancestor (ADR-078): the value lives under the
    /// owning ancestor schema's bucket, not `node_type`'s own bucket
    /// (`NodeService::bucket_properties_by_owner`). Row selection must still
    /// filter on the node's real `node_type`, while the JSON extraction path
    /// must use `bucket` — reading from `node_type`'s own bucket for such a
    /// field would silently never match.
    #[tokio::test]
    async fn bucket_distinct_from_node_type_reads_the_owning_ancestors_bucket() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let mut node = Node::new(
            "person_sub".to_string(),
            "Inherited email".to_string(),
            // The value is bucketed under the ANCESTOR schema id ("person"),
            // not under the node's own type ("person_sub") — exactly as
            // `bucket_properties_by_owner` stores an inherited field's value.
            json!({ "person": { "email": "a@x.com" } }),
        );
        node.lifecycle_status = "active".to_string();
        let id = node.id.clone();
        store.create_node(node, None, None).await?;

        // Row-filtered by the real node_type, extracted from the owner bucket.
        let hit = store
            .find_conflicting_unique("person_sub", "person", "email", "a@x.com", None, false)
            .await?;
        assert_eq!(
            hit,
            Some(id),
            "extraction must read from `bucket` (the owning ancestor schema), \
             not from `node_type`'s own bucket"
        );

        // Extracting from node_type's own bucket instead must NOT match —
        // pins the exact failure mode this function used to have.
        let miss = store
            .find_conflicting_unique("person_sub", "person_sub", "email", "a@x.com", None, false)
            .await?;
        assert_eq!(
            miss, None,
            "the node's own (empty, for an inherited-only field) bucket must not match"
        );
        Ok(())
    }
}

#[cfg(test)]
mod title_contains_stem_fallback_tests {
    use super::*;
    use crate::models::NodeQuery;
    use serde_json::json;
    use tempfile::TempDir;

    async fn bare_store() -> Result<(Arc<SqliteStore>, TempDir)> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = Arc::new(SqliteStore::new(db_path).await?);
        Ok((store, temp_dir))
    }

    async fn make_task(store: &SqliteStore, title: &str) -> Result<String> {
        let mut node = Node::new("task".to_string(), title.to_string(), json!({}));
        node.title = Some(title.to_string());
        let id = node.id.clone();
        store.create_node(node, None, None).await?;
        Ok(id)
    }

    #[test]
    fn like_contains_pattern_escapes_wildcards_but_not_the_surrounding_ones() {
        // The term's own metacharacters are escaped; the %…% the helper adds
        // around it stays live, or the pattern would match nothing.
        assert_eq!(SqliteStore::like_contains_pattern("50%"), "%50\\%%");
        assert_eq!(SqliteStore::like_contains_pattern("user_id"), "%user\\_id%");
        // The escape character is escaped first, so a trailing backslash can't
        // consume the escape of whatever follows it.
        assert_eq!(SqliteStore::like_contains_pattern("a\\b"), "%a\\\\b%");
        assert_eq!(SqliteStore::like_contains_pattern("Plain"), "%plain%");
    }

    /// A `%` is a search for the literal character, not a wildcard.
    ///
    /// The decoy title shares the term's non-wildcard text ("50" … "capacity")
    /// but has no literal `%`, so an unescaped `LIKE '%50% capacity%'` matches
    /// both rows while the escaped pattern matches only the first. A decoy
    /// without that shared text would let this pass unescaped and prove
    /// nothing.
    #[tokio::test]
    async fn percent_in_a_search_term_matches_literally() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let with_percent = make_task(&store, "Battery at 50% capacity").await?;
        make_task(&store, "Battery at 50 units capacity").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("50% capacity".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(
            nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec![with_percent.as_str()],
            "only the title actually containing a literal '%' should match"
        );
        Ok(())
    }

    /// `_` is a single-character LIKE wildcard; unescaped, `user_id` would also
    /// match `userXid`.
    #[tokio::test]
    async fn underscore_in_a_search_term_matches_literally() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let literal = make_task(&store, "Rename user_id across the schema").await?;
        make_task(&store, "Rename userXid across the schema").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("user_id".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(
            nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec![literal.as_str()],
            "an underscore must not act as a single-character wildcard"
        );
        Ok(())
    }

    /// Pins the builder's `\` doubling against the SQL's `ESCAPE '\'` clause.
    ///
    /// Unlike the `%`/`_` cases, this does not fail if escaping is removed
    /// wholesale — with no ESCAPE clause a backslash is an ordinary character
    /// either way. What it catches is the two halves drifting apart: doubling
    /// without the clause, or the clause without the doubling, each of which
    /// would make a backslashed term match the wrong rows. Windows paths make
    /// that worth guarding.
    #[tokio::test]
    async fn backslash_in_a_search_term_matches_literally() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let literal = make_task(&store, "Path C:\\Users\\shared").await?;
        make_task(&store, "Unrelated errand").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                content_contains: Some("C:\\Users".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(
            nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec![literal.as_str()]
        );
        Ok(())
    }

    /// The same escaping must hold for the @-mention picker, which builds its
    /// own LIKE query rather than going through `build_scalar_conditions`.
    #[tokio::test]
    async fn mention_autocomplete_treats_wildcards_literally() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_task(&store, "Quarterly planning").await?;
        make_task(&store, "Budget review").await?;

        let matches = store.mention_autocomplete("%", None).await?;

        assert!(
            matches.is_empty(),
            "a bare % must not surface every titled node in the mention picker; got {:?}",
            matches.iter().map(|n| &n.title).collect::<Vec<_>>()
        );
        Ok(())
    }

    /// An archived node participates in nothing (ADR-087 §2), so the @-mention
    /// picker offers only the active one of two matching titles — and offers
    /// the other again once it is unarchived.
    #[tokio::test]
    async fn mention_autocomplete_skips_archived_nodes_until_unarchived() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let active = make_task(&store, "Quarterly planning").await?;
        let archived = make_task(&store, "Quarterly retro").await?;
        let set_status = |status: &str| NodeUpdate {
            lifecycle_status: Some(status.to_string()),
            ..Default::default()
        };
        let offered = || async {
            let mut ids: Vec<String> = store
                .mention_autocomplete("quarterly", None)
                .await?
                .into_iter()
                .map(|n| n.id)
                .collect();
            ids.sort();
            Ok::<_, anyhow::Error>(ids)
        };

        store
            .update_node(
                &archived,
                set_status("archived"),
                None,
                crate::db::WriteContext::default(),
            )
            .await?;
        assert_eq!(offered().await?, vec![active.clone()]);

        store
            .update_node(
                &archived,
                set_status("active"),
                None,
                crate::db::WriteContext::default(),
            )
            .await?;
        let mut both = vec![active, archived];
        both.sort();
        assert_eq!(offered().await?, both);
        Ok(())
    }

    #[tokio::test]
    async fn exact_substring_still_matches_without_fallback() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let id = make_task(&store, "Buy something from grocery store").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("grocery store".to_string()),
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, id);
        Ok(())
    }

    #[tokio::test]
    async fn word_variant_falls_back_to_stem_match() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let id = make_task(&store, "Buy something from grocery store").await?;

        // "groceries" is not a substring of "grocery store" in either
        // direction — the exact match misses, so the stem fallback should
        // still find it: "groceries" and "grocery" share the stem "grocery".
        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("groceries".to_string()),
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, id);
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_words_with_shared_prefix_do_not_match() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_task(&store, "Put the cart in the hallway").await?;
        make_task(&store, "Read the new part number").await?;

        // The reverse-direction case is what actually exercises the fallback:
        // "cart" IS a substring of "carton" (and "part" of "party"), so those
        // queries already match on exact substring and never reach the stem
        // fallback. Querying the LONGER word against a title with only the
        // SHORTER one is what a fixed-length shared-prefix fallback would
        // false-positive on ("carton" vs "cart", "party" vs "part") —
        // stemming must not.
        for query in ["carton", "party", "ready"] {
            let nodes = store
                .query_nodes(NodeQuery {
                    title_contains: Some(query.to_string()),
                    node_type: Some("task".to_string()),
                    ..Default::default()
                })
                .await?;
            assert!(
                nodes.is_empty(),
                "query {:?} should not match an unrelated word sharing its prefix, got: {:?}",
                query,
                nodes.iter().map(|n| &n.title).collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn plural_variants_match_in_both_directions() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let id = make_task(&store, "Pack the boxes for the move").await?;

        // Singular query against plural title word.
        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("box".to_string()),
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, id);
        Ok(())
    }

    #[tokio::test]
    async fn fallback_respects_node_type_filter() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_task(&store, "Buy something from grocery store").await?;

        // Same title-word overlap, but scoped to a node_type with no matches.
        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("groceries".to_string()),
                node_type: Some("text".to_string()),
                ..Default::default()
            })
            .await?;
        assert!(nodes.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn genuinely_unrelated_query_returns_empty() -> Result<()> {
        let (store, _t) = bare_store().await?;
        make_task(&store, "Buy something from grocery store").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("quarterly report".to_string()),
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;
        assert!(nodes.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn multi_token_matches_are_ranked_by_match_count_before_limit() -> Result<()> {
        let (store, _t) = bare_store().await?;
        // Matches only the low-signal "buy" token.
        make_task(&store, "Buy new running shoes").await?;
        // Matches both "buy" and a stem of "tickets".
        let best_id = make_task(&store, "Buy tickets for the concert").await?;
        // Matches only "buy" too.
        make_task(&store, "Buy a book for the trip").await?;

        // With limit=1, the OR-matching fallback would (pre-ranking) return an
        // arbitrary one of three "buy"-matching tasks in table order. Ranking
        // by distinct-query-token match count must put the task matching BOTH
        // query words first, so a `limit`-truncated result still surfaces it.
        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("buy tickets".to_string()),
                node_type: Some("task".to_string()),
                limit: Some(1),
                ..Default::default()
            })
            .await?;
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            nodes[0].id, best_id,
            "the task matching both query tokens must rank first, not be truncated out"
        );
        Ok(())
    }

    #[tokio::test]
    async fn stem_fallback_finds_recent_match_regardless_of_irrelevant_node_count() -> Result<()> {
        let (store, _t) = bare_store().await?;

        // Seed far more titled, irrelevant nodes than the candidate cap —
        // none of these share a stem with the "groceries" query below, so
        // they only exist to make the candidate pool larger than the cap.
        for i in 0..(super::TITLE_STEM_FALLBACK_CANDIDATE_CAP + 50) {
            make_task(&store, &format!("Unrelated placeholder item {i}")).await?;
        }

        // Created last, so it is the most-recently-modified titled node and
        // is guaranteed to land inside the capped, recency-ordered
        // candidate window no matter how many irrelevant nodes precede it.
        let id = make_task(&store, "Buy something from grocery store").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("groceries".to_string()),
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(
            nodes.len(),
            1,
            "the fallback must still find a recent match even with far more \
             irrelevant titled nodes than the candidate cap — result quality \
             must not degrade as the irrelevant-node count grows past the cap"
        );
        assert_eq!(nodes[0].id, id);
        Ok(())
    }

    #[tokio::test]
    async fn stem_fallback_candidate_scan_is_actually_bounded() -> Result<()> {
        let (store, _t) = bare_store().await?;

        // Created first, so it is the OLDEST titled node in the store.
        make_task(&store, "Buy something from grocery store").await?;

        // Exactly CAP more-recently-modified titled nodes follow it, which
        // pushes the match above outside the capped, recency-ordered
        // candidate window (the newest CAP rows are all "Unrelated …").
        for i in 0..super::TITLE_STEM_FALLBACK_CANDIDATE_CAP {
            make_task(&store, &format!("Unrelated placeholder item {i}")).await?;
        }

        let nodes = store
            .query_nodes(NodeQuery {
                title_contains: Some("groceries".to_string()),
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;

        assert!(
            nodes.is_empty(),
            "a stem match older than the CAP most-recently-modified titled \
             nodes must be excluded from the candidate pool — this is the \
             documented degradation the cap trades for a bounded scan. If \
             this assertion fails because a match WAS found, the candidate \
             scan is no longer actually bounded (cap or ORDER BY regressed)."
        );
        Ok(())
    }

    #[test]
    fn stem_word_true_positives() {
        assert_eq!(SqliteStore::stem_word("groceries"), "grocery");
        assert_eq!(SqliteStore::stem_word("grocery"), "grocery");
        assert_eq!(SqliteStore::stem_word("tasks"), "task");
        assert_eq!(SqliteStore::stem_word("boxes"), "box");
        assert_eq!(SqliteStore::stem_word("box"), "box");
    }

    #[test]
    fn stem_word_does_not_over_strip_unrelated_words() {
        // These must NOT stem to the same value as a shorter unrelated word —
        // the false positives a fixed-length shared-prefix match produced.
        assert_ne!(
            SqliteStore::stem_word("carton"),
            SqliteStore::stem_word("cart")
        );
        assert_ne!(
            SqliteStore::stem_word("party"),
            SqliteStore::stem_word("part")
        );
        assert_ne!(
            SqliteStore::stem_word("ready"),
            SqliteStore::stem_word("read")
        );
        assert_ne!(SqliteStore::stem_word("iss"), SqliteStore::stem_word("is"));
    }

    #[test]
    fn stem_word_known_gaps_are_false_negatives_not_false_positives() {
        // Documented limitation: consonant-doubling gerunds and silent-e
        // plurals don't stem equal. This is intentional — a missed match is
        // safer than a spurious one for a fallback matcher.
        assert_ne!(
            SqliteStore::stem_word("running"),
            SqliteStore::stem_word("run")
        );
        assert_ne!(
            SqliteStore::stem_word("dates"),
            SqliteStore::stem_word("date")
        );
    }
}

#[cfg(test)]
mod query_nodes_order_and_scoping_tests {
    use super::*;
    use crate::models::{NodeQuery, OrderBy};
    use serde_json::json;
    use tempfile::TempDir;

    async fn bare_store() -> Result<(Arc<SqliteStore>, TempDir)> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = Arc::new(SqliteStore::new(db_path).await?);
        Ok((store, temp_dir))
    }

    /// Insert a node whose stored `created_at` is the supplied one, so tests
    /// get deterministic, well-separated timestamps instead of racing the
    /// clock's resolution. `create_node` stamps the current time, so the
    /// supplied value is written over it afterwards.
    async fn make_node_at(
        store: &SqliteStore,
        node_type: &str,
        content: &str,
        created_at: DateTime<Utc>,
    ) -> Result<String> {
        let node = Node::new(node_type.to_string(), content.to_string(), json!({}));
        let id = node.id.clone();
        store.create_node(node, None, None).await?;
        store
            .write()
            .await
            .execute(
                "UPDATE node SET created_at = ?1 WHERE id = ?2",
                vec![
                    libsql::Value::Text(created_at.to_rfc3339()),
                    libsql::Value::Text(id.clone()),
                ],
            )
            .await?;
        Ok(id)
    }

    /// Timestamps handed to `make_node_at` are the ones persisted and ordered
    /// by, even when they run against insertion order.
    #[tokio::test]
    async fn make_node_at_persists_the_supplied_created_at() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let base = Utc::now();

        // Inserted oldest-supplied-last, so wall-clock stamping would invert it.
        let newest = make_node_at(
            &store,
            "task",
            "newest",
            base + chrono::Duration::seconds(20),
        )
        .await?;
        let middle = make_node_at(
            &store,
            "task",
            "middle",
            base + chrono::Duration::seconds(10),
        )
        .await?;
        let oldest = make_node_at(&store, "task", "oldest", base).await?;

        let stored = store.get_node(&oldest).await?.expect("node exists");
        assert_eq!(stored.created_at, base);

        let ordered = store
            .query_nodes(NodeQuery {
                node_type: Some("task".to_string()),
                order_by: Some(OrderBy::CreatedDesc),
                ..Default::default()
            })
            .await?;
        let ids: Vec<String> = ordered.into_iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![newest, middle, oldest]);
        Ok(())
    }

    /// Regression test for the bug where `query_nodes` applied LIMIT/OFFSET
    /// over an unordered `SELECT * FROM node` result set: `order_by` was
    /// accepted on `NodeFilter`/`NodeQuery` but never turned into a SQL
    /// `ORDER BY`, so pagination sliced an effectively arbitrary subset and
    /// could return different rows (or the same rows reordered) across two
    /// otherwise-identical calls. Twelve nodes get explicit, strictly
    /// increasing `created_at` timestamps; a correct `CreatedDesc` query must
    /// therefore return them newest-first, with adjacent pages tiling the
    /// full set exactly once each, and repeated calls must agree with each
    /// other and with that ground truth — not just with themselves.
    #[tokio::test]
    async fn order_by_created_desc_yields_stable_correctly_ordered_pagination() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let base = Utc::now();

        let mut ascending_ids = Vec::new();
        for i in 0..12i64 {
            let id = make_node_at(
                &store,
                "task",
                &format!("Task {}", i),
                base + chrono::Duration::seconds(i),
            )
            .await?;
            ascending_ids.push(id);
        }
        // Newest-first is the reverse of insertion order, since each node got
        // a strictly later `created_at` than the one before it.
        let mut expected_desc_ids = ascending_ids.clone();
        expected_desc_ids.reverse();

        let query = |limit: usize, offset: usize| NodeQuery {
            node_type: Some("task".to_string()),
            order_by: Some(OrderBy::CreatedDesc),
            limit: Some(limit),
            offset: Some(offset),
            ..Default::default()
        };

        let page1 = store.query_nodes(query(6, 0)).await?;
        let page2 = store.query_nodes(query(6, 6)).await?;
        let page1_ids: Vec<String> = page1.iter().map(|n| n.id.clone()).collect();
        let page2_ids: Vec<String> = page2.iter().map(|n| n.id.clone()).collect();

        assert_eq!(
            page1_ids,
            expected_desc_ids[0..6].to_vec(),
            "page 1 must be the 6 newest nodes, newest first"
        );
        assert_eq!(
            page2_ids,
            expected_desc_ids[6..12].to_vec(),
            "page 2 must be the 6 oldest nodes, still newest-first within the page"
        );

        // The two pages tiled together, in order, must reconstruct the full
        // CreatedDesc ordering exactly — no row repeated across the page
        // boundary and none skipped, which is exactly what an unordered
        // LIMIT/OFFSET could get wrong.
        let mut combined = page1_ids.clone();
        combined.extend(page2_ids.clone());
        assert_eq!(combined, expected_desc_ids);

        // Repeating the identical query (same filter, same page) multiple
        // times must return the identical rows in the identical order every
        // time — this is the actual "stable pagination" property, not just
        // that a single call is internally ordered.
        for attempt in 0..3 {
            let repeat = store.query_nodes(query(6, 6)).await?;
            let repeat_ids: Vec<String> = repeat.iter().map(|n| n.id.clone()).collect();
            assert_eq!(
                repeat_ids, page2_ids,
                "attempt {attempt}: repeated identical query must return the identical page"
            );
        }

        Ok(())
    }

    /// Without `order_by`, behavior is unchanged (store-defined order) —
    /// this just pins that a `None` order_by doesn't panic or otherwise
    /// misbehave now that the field flows all the way to SQL.
    #[tokio::test]
    async fn no_order_by_still_returns_all_matching_rows() -> Result<()> {
        let (store, _t) = bare_store().await?;
        for i in 0..5 {
            make_node_at(&store, "task", &format!("Task {}", i), Utc::now()).await?;
        }
        let nodes = store
            .query_nodes(NodeQuery {
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;
        assert_eq!(nodes.len(), 5);
        Ok(())
    }

    /// Regression test: the `content_contains` branch used to return early
    /// with a bare `SELECT * FROM node WHERE LOWER(content) LIKE ?1`,
    /// dropping `node_type` (and `ids`/`title_contains`) entirely — so a
    /// content search "scoped" to one node type actually matched content in
    /// every type. Two node types share the same content substring; a query
    /// scoped to `task` must return only the task matches.
    #[tokio::test]
    async fn content_contains_combines_with_node_type_via_and() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let now = Utc::now();
        let task_a = make_node_at(&store, "task", "schedule the team meeting", now).await?;
        let task_b = make_node_at(&store, "task", "reschedule the client meeting", now).await?;
        // Same content substring, different node_type — must NOT leak into a
        // `node_type: "task"`-scoped content search.
        make_node_at(&store, "text", "notes from last week's meeting", now).await?;
        make_node_at(&store, "collection", "meeting rooms", now).await?;

        let nodes = store
            .query_nodes(NodeQuery {
                content_contains: Some("meeting".to_string()),
                node_type: Some("task".to_string()),
                ..Default::default()
            })
            .await?;

        let ids: std::collections::HashSet<String> = nodes.into_iter().map(|n| n.id).collect();
        assert_eq!(
            ids,
            [task_a, task_b].into_iter().collect(),
            "content_contains scoped to node_type=task must return only task matches, \
             not matches from every type"
        );
        Ok(())
    }

    /// Regression test: the same dropped-filter bug for `ids` scoping — a
    /// content search restricted to an explicit id set (e.g. a collection's
    /// members) must not return content matches from nodes OUTSIDE that set.
    /// Also exercises `node_type` + `ids` + `content_contains` combined,
    /// matching how `ops::query_nodes` composes a collection-scoped,
    /// type-filtered content search in practice.
    #[tokio::test]
    async fn content_contains_combines_with_ids_and_node_type_via_and() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let now = Utc::now();
        // In scope: task, in the id set, matches content.
        let in_scope = make_node_at(&store, "task", "urgent: fix the meeting bug", now).await?;
        // Out of scope by id: same type, same content match, NOT in the id set.
        make_node_at(&store, "task", "urgent: another meeting bug", now).await?;
        // Out of scope by type: in the id set, but wrong node_type.
        let out_of_scope_by_type =
            make_node_at(&store, "text", "urgent: meeting bug notes", now).await?;

        let nodes = store
            .query_nodes(NodeQuery {
                content_contains: Some("meeting bug".to_string()),
                node_type: Some("task".to_string()),
                ids: Some(vec![in_scope.clone(), out_of_scope_by_type.clone()]),
                ..Default::default()
            })
            .await?;

        let ids: Vec<String> = nodes.into_iter().map(|n| n.id).collect();
        assert_eq!(
            ids,
            vec![in_scope],
            "content_contains + node_type + ids must AND together: only the node that \
             satisfies content, type, AND id-scope should be returned"
        );
        Ok(())
    }

    /// Regression test: `content_contains` must also compose with
    /// `title_contains` rather than the title condition being silently
    /// dropped once a content filter is present.
    #[tokio::test]
    async fn content_contains_combines_with_title_contains_via_and() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let now = Utc::now();
        let mut matching = Node::new(
            "task".to_string(),
            "notes about the quarterly meeting".to_string(),
            json!({}),
        );
        matching.title = Some("Quarterly Planning".to_string());
        matching.created_at = now;
        let matching_id = matching.id.clone();
        store.create_node(matching, None, None).await?;

        // Same content match, different title — must be excluded once
        // title_contains is also part of the query.
        let mut wrong_title = Node::new(
            "task".to_string(),
            "notes about the quarterly meeting".to_string(),
            json!({}),
        );
        wrong_title.title = Some("Random Grocery List".to_string());
        wrong_title.created_at = now;
        store.create_node(wrong_title, None, None).await?;

        let nodes = store
            .query_nodes(NodeQuery {
                content_contains: Some("quarterly meeting".to_string()),
                title_contains: Some("Quarterly Planning".to_string()),
                ..Default::default()
            })
            .await?;

        let ids: Vec<String> = nodes.into_iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![matching_id]);
        Ok(())
    }

    /// `count_nodes` must agree with `query_nodes(...).len()` for the same
    /// filter across every priority tier (scalar AND-chain, `ids` scoping,
    /// `mentioned_by`) — it shares `build_scalar_conditions` with
    /// `query_nodes` specifically so the two can't drift apart.
    #[tokio::test]
    async fn count_nodes_agrees_with_query_nodes_len_across_filter_shapes() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let now = Utc::now();

        let task_a = make_node_at(&store, "task", "schedule the team meeting", now).await?;
        let _task_b = make_node_at(&store, "task", "reschedule the client meeting", now).await?;
        let text_c = make_node_at(&store, "text", "notes from the meeting", now).await?;
        make_node_at(&store, "collection", "meeting rooms", now).await?;

        // Plain node_type filter.
        let by_type = NodeQuery {
            node_type: Some("task".to_string()),
            ..Default::default()
        };
        assert_eq!(
            store.count_nodes(&by_type).await?,
            store.query_nodes(by_type).await?.len() as i64
        );

        // content_contains + node_type AND-chain.
        let content_and_type = NodeQuery {
            content_contains: Some("meeting".to_string()),
            node_type: Some("task".to_string()),
            ..Default::default()
        };
        let count = store.count_nodes(&content_and_type).await?;
        assert_eq!(count, 2, "only the two tasks match content AND type");
        assert_eq!(
            count,
            store.query_nodes(content_and_type).await?.len() as i64
        );

        // ids scoping, combined with a scalar condition.
        let ids_scoped = NodeQuery {
            content_contains: Some("meeting".to_string()),
            ids: Some(vec![task_a.clone(), text_c.clone()]),
            ..Default::default()
        };
        assert_eq!(
            store.count_nodes(&ids_scoped).await?,
            store.query_nodes(ids_scoped).await?.len() as i64
        );

        // Empty ids set: count_nodes must short-circuit to 0, mirroring
        // query_nodes's "empty id set ⇒ no rows can match".
        let empty_ids = NodeQuery {
            ids: Some(vec![]),
            ..Default::default()
        };
        assert_eq!(store.count_nodes(&empty_ids).await?, 0);

        // mentioned_by (join-based path, bypasses build_scalar_conditions
        // entirely).
        let mentioner = Node::new(
            "text".to_string(),
            "mentions someone".to_string(),
            json!({}),
        );
        let mentioner_id = mentioner.id.clone();
        store.create_node(mentioner, None, None).await?;
        // mentioned_by semantics (see query_nodes's mentioned_by branch):
        // `in_node` is the returned/target node, `out_node` is the "by" node.
        store
            .create_generic_relationship(&task_a, &mentioner_id, "mentions", None, &json!({}))
            .await?;
        let mentioned_by_query = NodeQuery {
            mentioned_by: Some(mentioner_id.clone()),
            ..Default::default()
        };
        assert_eq!(
            store.count_nodes(&mentioned_by_query).await?,
            1,
            "task_a is the only node mentioned by mentioner_id"
        );
        assert_eq!(
            store.count_nodes(&mentioned_by_query).await?,
            store.query_nodes(mentioned_by_query).await?.len() as i64
        );

        // Query with no conditions at all must count every row in the table —
        // agreeing with an unfiltered query_nodes.
        let all = NodeQuery::default();
        assert_eq!(
            store.count_nodes(&all).await?,
            store.query_nodes(all).await?.len() as i64
        );

        Ok(())
    }

    /// `count_roots` must agree with `get_roots(None, None).await?.len()` —
    /// they share the same `WHERE` clause by construction, but this pins the
    /// contract so the two can never silently diverge.
    #[tokio::test]
    async fn count_roots_agrees_with_get_roots_len() -> Result<()> {
        let (store, _t) = bare_store().await?;

        assert_eq!(
            store.count_roots(false).await?,
            0,
            "a fresh store has no nodes"
        );

        let root_a = store
            .create_node(
                Node::new("text".to_string(), "root a".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        store
            .create_node(
                Node::new("text".to_string(), "root b".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        let child = store
            .create_node(
                Node::new("text".to_string(), "child of a".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        // has_child semantics (see get_children/get_roots): `in_node` is the
        // parent, `out_node` is the child.
        store
            .create_generic_relationship(
                &root_a.id,
                &child.id,
                "has_child",
                None,
                &json!({"order": 0.0}),
            )
            .await?;

        let roots = store.get_roots(None, None, false).await?;
        assert_eq!(roots.len(), 2, "child should not count as a root");
        assert_eq!(store.count_roots(false).await?, roots.len() as i64);
        Ok(())
    }
}

#[cfg(test)]
mod query_nodes_wildcard_type_tests {
    use super::*;
    use crate::models::NodeQuery;
    use serde_json::json;
    use tempfile::TempDir;

    async fn bare_store() -> Result<(Arc<SqliteStore>, TempDir)> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = Arc::new(SqliteStore::new(db_path).await?);
        Ok((store, temp_dir))
    }

    async fn make_node(store: &SqliteStore, node_type: &str, content: &str) -> Result<String> {
        let node = Node::new(node_type.to_string(), content.to_string(), json!({}));
        let id = node.id.clone();
        store.create_node(node, None, None).await?;
        Ok(id)
    }

    /// A saved query's `node_type: "*"` must return nodes of every type, not
    /// zero rows — the same "all types" meaning `QueryService::build_query`
    /// already gives `target_type == "*"` for the agent-facing query engine.
    #[tokio::test]
    async fn wildcard_node_type_returns_every_type() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let task_id = make_node(&store, "task", "Buy milk").await?;
        let text_id = make_node(&store, "text", "Some note").await?;
        let date_id = make_node(&store, "date", "2026-08-27").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                node_type: Some("*".to_string()),
                limit: Some(50),
                ..Default::default()
            })
            .await?;

        let ids: std::collections::HashSet<_> = nodes.iter().map(|n| n.id.clone()).collect();
        assert!(ids.contains(&task_id));
        assert!(ids.contains(&text_id));
        assert!(ids.contains(&date_id));
        Ok(())
    }

    /// A concrete type still filters normally — the wildcard skip must not
    /// leak into the ordinary, non-"*" path.
    #[tokio::test]
    async fn concrete_node_type_still_filters() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let task_id = make_node(&store, "task", "Buy milk").await?;
        make_node(&store, "text", "Some note").await?;

        let nodes = store
            .query_nodes(NodeQuery {
                node_type: Some("task".to_string()),
                limit: Some(50),
                ..Default::default()
            })
            .await?;

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, task_id);
        Ok(())
    }
}

/// Regression coverage for a subtree whose descendant count crosses SQLite's
/// compiled `SQLITE_MAX_VARIABLE_NUMBER` (32766, verified against the vendored
/// `libsql-ffi` build — see the `ID_CHUNK` comments throughout this module).
/// Below the fix, `delete_subtree_atomic` and `get_subtree_with_relationships`
/// each built one `IN (...)` with a bound parameter per subtree id; past the
/// ceiling the statement fails to *prepare* (not merely to bind), so the whole
/// operation aborted before touching a single row — a subtree that large was
/// permanently undeletable and unopenable.
///
/// **Gated behind `RUN_LONG_TESTS=1`** (the env var `rust:test:long` already
/// wires up) and skipped otherwise: creating 30k+ nodes and deleting them
/// again runs each `node` INSERT/DELETE through the FTS5 sync triggers
/// (`db::schema`), which dominates the cost at this row
/// count — measured ~90-390s per test depending on machine load, far past
/// what belongs in the default `cargo test` / `bun run test:all` / pre-push
/// path. Run explicitly before merging a change to this chunking:
/// `RUN_LONG_TESTS=1 cargo test --lib -p nodespace-core large_subtree_chunking_tests -- --nocapture`.
#[cfg(test)]
mod large_subtree_chunking_tests {
    use super::*;
    use tempfile::TempDir;

    /// Skip unless explicitly opted in — see the module doc comment.
    macro_rules! require_long_tests {
        () => {
            if std::env::var("RUN_LONG_TESTS").is_err() {
                eprintln!(
                    "skipping {}: set RUN_LONG_TESTS=1 to run (creates 30k+ nodes; slow)",
                    module_path!()
                );
                return Ok(());
            }
        };
    }

    async fn bare_store() -> Result<(Arc<SqliteStore>, TempDir)> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = Arc::new(SqliteStore::new(db_path).await?);
        Ok((store, temp_dir))
    }

    /// One past SQLite's compiled ceiling, so a single unchunked `IN (...)`
    /// over `root + descendants` (32767 + 1 = 32768 bound params) cannot
    /// possibly succeed — proving the fix actually chunks rather than merely
    /// happening to stay under the line by coincidence of test size.
    const DESCENDANT_COUNT: usize = 32_767;

    /// Create `root_id` plus `count` flat `has_child` descendants directly
    /// with large multi-row `INSERT`s, bypassing the store's node-by-node
    /// `bulk_create_hierarchy` (too slow at this scale for a test — it does
    /// two round trips per node plus a `get_node` per id for notification).
    /// All descendants are direct children of the root: this is the same
    /// "wide" shape `import dir` produces for a large flat folder, and it
    /// keeps every recursive CTE well under its own depth cap (`depth < 100`)
    /// while still exercising the exact `IN (...)` chunking under test.
    async fn seed_flat_subtree(
        store: &SqliteStore,
        root_id: &str,
        count: usize,
    ) -> Result<Vec<String>> {
        let now = Utc::now().to_rfc3339();
        let child_ids: Vec<String> = (0..count)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();

        // created_at/modified_at and the root id are embedded as SQL literals
        // rather than bound params — they're constant across every row, and
        // both are values this test generates itself (a UUID and an RFC3339
        // timestamp), never external input, so literal-embedding carries no
        // injection risk. Only the per-row id varies, which keeps the bound
        // parameter count low enough to insert thousands of rows per
        // statement instead of one per round trip.
        const SEED_CHUNK: usize = 5_000;

        for chunk in child_ids.chunks(SEED_CHUNK) {
            let placeholders: Vec<String> = (1..=chunk.len())
                .map(|i| format!("(?{i}, 'text', '', '{{}}', NULL, 'active', 1, '{now}', '{now}')"))
                .collect();
            let sql = format!(
                "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES {}",
                placeholders.join(", ")
            );
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            store
                .write()
                .await
                .execute(&sql, params)
                .await
                .context("Failed to seed subtree node chunk")?;
        }

        for chunk in child_ids.chunks(SEED_CHUNK) {
            // `relationship.id` has a `DEFAULT (lower(hex(randomblob(16))))` —
            // omitting it from the column list lets SQLite mint it, so only
            // `out_node` needs a bound param per row.
            let placeholders: Vec<String> = (1..=chunk.len())
                .map(|i| {
                    format!(
                        "('{root_id}', ?{i}, 'has_child', 'child_of', '{{}}', 1, '{now}', '{now}')"
                    )
                })
                .collect();
            let sql = format!(
                "INSERT INTO relationship (in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) VALUES {}",
                placeholders.join(", ")
            );
            let params: Vec<libsql::Value> = chunk
                .iter()
                .map(|id| libsql::Value::Text(id.clone()))
                .collect();
            store
                .write()
                .await
                .execute(&sql, params)
                .await
                .context("Failed to seed subtree relationship chunk")?;
        }

        Ok(child_ids)
    }

    #[tokio::test]
    async fn get_subtree_with_relationships_survives_over_ceiling_descendant_count() -> Result<()> {
        require_long_tests!();
        let (store, _t) = bare_store().await?;
        let root = store
            .create_node(
                Node::new(
                    "text".to_string(),
                    "root".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await?;
        let child_ids = seed_flat_subtree(&store, &root.id, DESCENDANT_COUNT).await?;

        // Pre-fix, this failed to prepare the unchunked `SELECT * FROM node
        // WHERE id IN (...)` once `descendant_ids.len()` (root + descendants)
        // crossed 32766 — surfacing as "Failed to fetch subtree nodes" and
        // making the subtree unopenable.
        let (all_nodes, relationships) = store.get_subtree_with_relationships(&root.id).await?;

        assert_eq!(
            all_nodes.len(),
            DESCENDANT_COUNT + 1,
            "root + every descendant"
        );
        assert_eq!(
            relationships.len(),
            DESCENDANT_COUNT,
            "one has_child edge per descendant"
        );
        let returned_ids: HashSet<String> = all_nodes.iter().map(|n| n.id.clone()).collect();
        assert!(returned_ids.contains(&root.id));
        for id in &child_ids {
            assert!(
                returned_ids.contains(id),
                "descendant {id} missing from subtree load"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn delete_subtree_atomic_survives_over_ceiling_descendant_count() -> Result<()> {
        require_long_tests!();
        let (store, _t) = bare_store().await?;
        let root = store
            .create_node(
                Node::new(
                    "text".to_string(),
                    "root".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await?;
        let child_ids = seed_flat_subtree(&store, &root.id, DESCENDANT_COUNT).await?;

        let subtree_ids = store.collect_subtree_ids(&root.id).await?;
        assert_eq!(subtree_ids.len(), DESCENDANT_COUNT + 1);

        // Pre-fix, both the pre-delete fetch and the DELETE itself built one
        // unchunked `IN (...)` over `subtree_ids` — past the ceiling neither
        // statement could even prepare, and the whole call failed with
        // "Failed to fetch subtree nodes for deletion" / "Failed to delete
        // subtree nodes" without deleting anything.
        let outcome = store
            .delete_subtree_atomic(
                &root.id,
                root.version,
                &subtree_ids,
                None,
                None,
                crate::db::WriteContext::default(),
            )
            .await?
            .expect("target is at root.version");

        let SubtreeDeleteOutcome::Deleted(deleted_nodes) = outcome else {
            panic!("expected the subtree to be deleted, got {outcome:?}");
        };
        assert_eq!(deleted_nodes.len(), DESCENDANT_COUNT + 1);

        // The whole subtree — root and every descendant — is actually gone,
        // not partially deleted by a chunk loop that ran outside the
        // transaction and aborted partway through.
        assert!(store.get_node(&root.id).await?.is_none());
        for id in [
            &child_ids[0],
            &child_ids[child_ids.len() / 2],
            &child_ids[child_ids.len() - 1],
        ] {
            assert!(
                !store.node_exists(id).await?,
                "descendant {id} survived the delete"
            );
        }

        // Chunking the DELETE didn't split it out of the transaction that
        // holds the OCC re-check: a second delete attempt against the same
        // (now-nonexistent) target is the documented idempotent no-op, not a
        // version-conflict error, which is only possible if the very first
        // call's chunks committed together as one unit.
        let again = store
            .delete_subtree_atomic(
                &root.id,
                root.version,
                &subtree_ids,
                None,
                None,
                crate::db::WriteContext::default(),
            )
            .await?
            .expect("target is at root.version");
        assert!(matches!(again, SubtreeDeleteOutcome::NotFound), "{again:?}");

        Ok(())
    }

    /// Twice the production `ID_CHUNK` (900); the id list is `root +
    /// MULTI_CHUNK_COUNT` (1801), which `.chunks(900)` splits into 3 (900,
    /// 900, 1) — big enough to actually exercise the chunk-loop accumulation
    /// across more than one chunk (merge-across-chunks, not just a single
    /// chunk that happens to hold everything), nowhere near SQLite's 32766
    /// ceiling.
    /// Unlike `DESCENDANT_COUNT` above, this runs unconditionally in the
    /// default suite: the two ceiling-proving tests are the only ones slow
    /// enough to need `RUN_LONG_TESTS`, and a bug in the loop-and-merge logic
    /// itself (wrong accumulator, an off-by-one on the last chunk, a chunk's
    /// results overwriting instead of extending) would otherwise ship
    /// undetected by every test that runs by default.
    const MULTI_CHUNK_COUNT: usize = 1_800;

    #[tokio::test]
    async fn get_subtree_with_relationships_merges_results_across_multiple_chunks() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let root = store
            .create_node(
                Node::new(
                    "text".to_string(),
                    "root".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await?;
        let child_ids = seed_flat_subtree(&store, &root.id, MULTI_CHUNK_COUNT).await?;

        let (all_nodes, relationships) = store.get_subtree_with_relationships(&root.id).await?;

        assert_eq!(
            all_nodes.len(),
            MULTI_CHUNK_COUNT + 1,
            "root + every descendant"
        );
        assert_eq!(relationships.len(), MULTI_CHUNK_COUNT);
        let returned_ids: HashSet<String> = all_nodes.iter().map(|n| n.id.clone()).collect();
        for id in &child_ids {
            assert!(
                returned_ids.contains(id),
                "descendant {id} missing — a chunk's results were dropped, not merged"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn delete_subtree_atomic_deletes_across_multiple_chunks() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let root = store
            .create_node(
                Node::new(
                    "text".to_string(),
                    "root".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await?;
        let child_ids = seed_flat_subtree(&store, &root.id, MULTI_CHUNK_COUNT).await?;
        let subtree_ids = store.collect_subtree_ids(&root.id).await?;
        assert_eq!(subtree_ids.len(), MULTI_CHUNK_COUNT + 1);

        let outcome = store
            .delete_subtree_atomic(
                &root.id,
                root.version,
                &subtree_ids,
                None,
                None,
                crate::db::WriteContext::default(),
            )
            .await?
            .expect("target is at root.version");

        let SubtreeDeleteOutcome::Deleted(deleted_nodes) = outcome else {
            panic!("expected the subtree to be deleted, got {outcome:?}");
        };
        assert_eq!(deleted_nodes.len(), MULTI_CHUNK_COUNT + 1);
        assert!(store.get_node(&root.id).await?.is_none());
        for id in &child_ids {
            assert!(
                !store.node_exists(id).await?,
                "descendant {id} survived the delete — a chunk's DELETE was skipped or its \
                 result silently dropped"
            );
        }
        Ok(())
    }

    /// `rename_schema_field_in_tx` walks `type_id`'s whole descendant
    /// closure; `MAX_EXTENDS_DEPTH` bounds depth, not fan-out, so the closure
    /// is chunked like the id lists above. `MULTI_CHUNK_COUNT` sibling
    /// subtypes plus the base make a closure of 1801 — three chunks — with
    /// one instance per type, so an instance of a type in any chunk that was
    /// dropped (or a chunk whose `affected` count was overwritten rather
    /// than added) fails the assertions below. Like the other
    /// `MULTI_CHUNK_COUNT` tests this proves merge-across-chunks, not the
    /// bound-parameter ceiling itself — 1801 binds is well under 32766.
    #[tokio::test]
    async fn rename_schema_field_in_tx_migrates_across_multiple_type_chunks() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let now = Utc::now().to_rfc3339();
        let base = "base_type";
        let subtypes: Vec<String> = (0..MULTI_CHUNK_COUNT)
            .map(|i| format!("sub_type_{i}"))
            .collect();

        // Schema nodes for the base and every subtype (the `extends` edges'
        // foreign keys need them), then one `extends` edge per subtype.
        let mut schema_ids = vec![base.to_string()];
        schema_ids.extend(subtypes.iter().cloned());
        let placeholders: Vec<String> = (1..=schema_ids.len())
            .map(|i| format!("(?{i}, 'schema', '', '{{}}', 'active', 1, '{now}', '{now}')"))
            .collect();
        store
            .write()
            .await
            .execute(
                &format!(
                    "INSERT INTO node (id, node_type, content, properties, lifecycle_status, version, created_at, modified_at) VALUES {}",
                    placeholders.join(", ")
                ),
                schema_ids
                    .iter()
                    .cloned()
                    .map(libsql::Value::Text)
                    .collect::<Vec<_>>(),
            )
            .await?;
        let placeholders: Vec<String> = (1..=subtypes.len())
            .map(|i| {
                format!(
                    "(?{i}, '{base}', '{}', '{{}}', 1, '{now}', '{now}')",
                    crate::models::schema::EXTENDS_RELATIONSHIP
                )
            })
            .collect();
        store
            .write()
            .await
            .execute(
                &format!(
                    "INSERT INTO relationship (in_node, out_node, relationship_type, properties, version, created_at, modified_at) VALUES {}",
                    placeholders.join(", ")
                ),
                subtypes
                    .iter()
                    .cloned()
                    .map(libsql::Value::Text)
                    .collect::<Vec<_>>(),
            )
            .await?;

        // One instance per type in the closure, each carrying the renamed
        // field under the BASE bucket (ADR-078 per-owner buckets).
        let instance_ids: Vec<String> = schema_ids.iter().map(|t| format!("inst_{t}")).collect();
        let placeholders: Vec<String> = (0..schema_ids.len())
            .map(|i| {
                format!(
                    "(?{}, ?{}, '', '{{\"{base}\":{{\"old\":\"v\"}}}}', 'active', 1, '{now}', '{now}')",
                    2 * i + 1,
                    2 * i + 2
                )
            })
            .collect();
        let params: Vec<libsql::Value> = instance_ids
            .iter()
            .zip(&schema_ids)
            .flat_map(|(id, ty)| {
                [
                    libsql::Value::Text(id.clone()),
                    libsql::Value::Text(ty.clone()),
                ]
            })
            .collect();
        store
            .write()
            .await
            .execute(
                &format!(
                    "INSERT INTO node (id, node_type, content, properties, lifecycle_status, version, created_at, modified_at) VALUES {}",
                    placeholders.join(", ")
                ),
                params,
            )
            .await?;

        let affected = store
            .with_transaction(|tx| {
                Box::pin(async move {
                    SqliteStore::rename_schema_field_in_tx(tx, "base_type", "old", "new").await
                })
            })
            .await?;
        assert_eq!(affected as usize, MULTI_CHUNK_COUNT + 1);

        let migrated = store.get_nodes_by_ids(&instance_ids).await?;
        assert_eq!(migrated.len(), instance_ids.len());
        for id in &instance_ids {
            let node = &migrated[id];
            let bucket = &node.properties[base];
            assert_eq!(
                bucket.get("new").and_then(|v| v.as_str()),
                Some("v"),
                "{id} was not migrated — its type's chunk was dropped: {bucket:?}"
            );
            assert!(bucket.get("old").is_none(), "{id} kept the old key");
            assert_eq!(
                node.version, 2,
                "{id}'s version must be bumped so a stale OCC write against it fails"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod knowledge_listing_tests {
    use super::*;
    use crate::models::NodeQuery;
    use serde_json::json;
    use tempfile::TempDir;

    /// A `title_contains` that misses on exact substring and falls through to
    /// the stem match still carries the listing's own conditions.
    #[tokio::test]
    async fn knowledge_listing_title_stem_fallback_keeps_the_listing_conditions() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
        let mut kept = Node::new(
            "task".to_string(),
            "Grocery store run".to_string(),
            json!({}),
        );
        kept.title = Some("Grocery store run".to_string());
        let kept_id = kept.id.clone();
        store.create_node(kept, None, None).await?;
        let mut system = Node::new(
            "tool".to_string(),
            "Grocery store tool".to_string(),
            json!({}),
        );
        system.title = Some("Grocery store tool".to_string());
        store.create_node(system, None, None).await?;

        // "groceries" is not a substring of either title, so the stem fallback runs.
        let found = store
            .list_knowledge_nodes(
                NodeQuery {
                    title_contains: Some("groceries".to_string()),
                    ..Default::default()
                },
                KnowledgeListing {
                    scope_types_only: true,
                },
            )
            .await?;
        let ids: Vec<&str> = found.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec![kept_id.as_str()]);
        Ok(())
    }

    /// A decision and a spec are knowledge: the default listing returns
    /// each root and the body line under it, as it does for a text document,
    /// and still leaves a system node out.
    #[tokio::test]
    async fn knowledge_listing_returns_decision_spec_roots_and_their_body() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;

        let mut expected = Vec::new();
        for node_type in ["decision", "spec"] {
            let root = Node::new(
                node_type.to_string(),
                "Storage choice".to_string(),
                json!({}),
            );
            let root_id = root.id.clone();
            store.create_node(root, None, None).await?;
            let body = Node::new(
                "text".to_string(),
                "Portability wins".to_string(),
                json!({}),
            );
            let body_id = body.id.clone();
            store.create_node(body, None, None).await?;
            store.move_node(&body_id, Some(&root_id), None).await?;
            expected.push(root_id);
            expected.push(body_id);
        }
        let system = Node::new("tool".to_string(), "A system tool".to_string(), json!({}));
        let system_id = system.id.clone();
        store.create_node(system, None, None).await?;

        let found = store
            .list_knowledge_nodes(
                NodeQuery::default(),
                KnowledgeListing {
                    scope_types_only: true,
                },
            )
            .await?;
        let ids: Vec<&str> = found.iter().map(|n| n.id.as_str()).collect();
        for id in &expected {
            assert!(ids.contains(&id.as_str()), "{id} should be listed: {ids:?}");
        }
        assert!(!ids.contains(&system_id.as_str()));
        Ok(())
    }

    /// The listing's root walk must reach `relationship` by the node it is
    /// leaving, through `idx_rel_out (out_node, relationship_type)`, and
    /// never drive off `idx_rel_type`, which scans every `has_child` edge per
    /// step. The statement is the one a newest-first listing runs, with the
    /// conditions built by the same function.
    #[tokio::test]
    async fn knowledge_listing_walks_to_the_root_by_the_endpoint_index() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;

        for scope_types_only in [true, false] {
            let conditions =
                knowledge_listing_conditions("node", KnowledgeListing { scope_types_only });
            let sql = format!(
                "EXPLAIN QUERY PLAN SELECT * FROM node WHERE {} ORDER BY {} LIMIT 20",
                conditions.join(" AND "),
                SqliteStore::order_by_sql(&OrderBy::ModifiedDesc)
            );
            let mut rows = store
                .read()
                .await?
                .query(&sql, ())
                .await
                .context("Failed to run EXPLAIN QUERY PLAN")?;
            let mut detail = String::new();
            while let Some(row) = rows.next().await? {
                let d: String = row.get(3)?; // (id, parent, notused, detail)
                detail.push_str(&d);
                detail.push(' ');
            }

            assert!(
                detail.contains("idx_rel_out"),
                "the root walk should use idx_rel_out; plan was: {detail}"
            );
            assert!(
                !detail.contains("idx_rel_type"),
                "the root walk must not drive off idx_rel_type; plan was: {detail}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod delete_order_tests {
    use super::*;
    use tempfile::TempDir;

    /// A store with a node `name` for each name, as roots.
    async fn store_with(names: &[&str]) -> Result<(SqliteStore, TempDir, Vec<String>)> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
        let mut ids = Vec::new();
        for name in names {
            let node = store
                .create_node(
                    Node::new("text".to_string(), name.to_string(), serde_json::json!({})),
                    None,
                    None,
                )
                .await?;
            ids.push(node.id);
        }
        Ok((store, temp_dir, ids))
    }

    /// Writes `has_child` edges with the given properties straight into the
    /// table, as older databases and malformed data hold them.
    async fn raw_has_child(
        store: &SqliteStore,
        edges: Vec<(String, String, &'static str)>,
    ) -> Result<()> {
        store
            .with_transaction(move |tx| {
                Box::pin(async move {
                    for (parent, child, properties) in edges {
                        tx.conn()
                            .execute(
                                "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
                                 VALUES (?1, ?2, ?3, 'has_child', 'child_of', ?4, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                                libsql::params![
                                    uuid::Uuid::new_v4().to_string(),
                                    parent,
                                    child,
                                    properties
                                ],
                            )
                            .await?;
                    }
                    Ok(())
                })
            })
            .await
    }

    fn contents(nodes: &[Node]) -> Vec<&str> {
        nodes.iter().map(|n| n.content.as_str()).collect()
    }

    /// A child edge whose order is stored as a whole number (older databases
    /// hold such edges) is ordered by it like any other, and the delete does
    /// not fail reading it: the note first, then the child with no order,
    /// then the others by order.
    #[tokio::test]
    async fn a_whole_number_sibling_order_is_read_and_ordered_by() -> Result<()> {
        let (store, _t, ids) = store_with(&["note", "second", "first", "unordered"]).await?;
        raw_has_child(
            &store,
            vec![
                (ids[0].clone(), ids[1].clone(), r#"{"order":2}"#),
                (ids[0].clone(), ids[2].clone(), r#"{"order":1}"#),
                (ids[0].clone(), ids[3].clone(), "{}"),
            ],
        )
        .await?;
        let subtree = store.collect_subtree_ids(&ids[0]).await?;
        let version = store.get_node(&ids[0]).await?.expect("note").version;
        let outcome = store
            .delete_subtree_atomic(
                &ids[0],
                version,
                &subtree,
                None,
                None,
                WriteContext::default(),
            )
            .await?
            .expect("no version conflict");
        let SubtreeDeleteOutcome::Deleted(deleted) = outcome else {
            panic!("the subtree is deleted: {outcome:?}");
        };
        assert_eq!(contents(&deleted), ["note", "unordered", "first", "second"]);
        Ok(())
    }

    /// A node with two parents in the delete set (a malformed pair of
    /// `has_child` edges) comes after both, whichever is named first.
    #[tokio::test]
    async fn a_node_with_two_parents_comes_after_both() -> Result<()> {
        let (store, _t, ids) = store_with(&["a", "b", "shared"]).await?;
        raw_has_child(
            &store,
            vec![
                (ids[0].clone(), ids[2].clone(), r#"{"order":1.0}"#),
                (ids[1].clone(), ids[2].clone(), r#"{"order":1.0}"#),
            ],
        )
        .await?;
        let deleted = store
            .bulk_delete(
                &[ids[0].clone(), ids[2].clone(), ids[1].clone()],
                None,
                WriteContext::default(),
            )
            .await?;
        assert_eq!(contents(&deleted), ["a", "b", "shared"]);
        Ok(())
    }
}

#[cfg(test)]
mod subtree_walk_cycle_tests {
    use super::*;
    use tempfile::TempDir;

    /// The subtree walk ends on a `has_child` cycle. The guards keep cycles
    /// out, so this one is written straight into the table; a walk that
    /// followed it for ever would hold the write guard inside
    /// `delete_subtree_atomic` and stop every writer. The walk runs on its
    /// own thread, so a walk that never ends fails the test instead of
    /// hanging it.
    #[test]
    fn subtree_walk_and_delete_end_on_a_has_child_cycle() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let outcome = runtime.block_on(async {
                let temp_dir = TempDir::new()?;
                let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
                let mut ids = Vec::new();
                for content in ["a", "b"] {
                    let node = store
                        .create_node(
                            Node::new("text".to_string(), content.to_string(), serde_json::json!({})),
                            None,
                            None,
                        )
                        .await?;
                    ids.push(node.id);
                }
                let (a, b) = (ids[0].clone(), ids[1].clone());
                let (cycle_a, cycle_b) = (a.clone(), b.clone());
                store
                    .with_transaction(move |tx| {
                        Box::pin(async move {
                            for (parent, child) in [(&cycle_a, &cycle_b), (&cycle_b, &cycle_a)] {
                                tx.conn()
                                    .execute(
                                        "INSERT INTO relationship (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
                                         VALUES (?1, ?2, ?3, 'has_child', 'child_of', '{\"order\":1.0}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                                        libsql::params![
                                            uuid::Uuid::new_v4().to_string(),
                                            parent.clone(),
                                            child.clone()
                                        ],
                                    )
                                    .await?;
                            }
                            Ok(())
                        })
                    })
                    .await?;

                let subtree_ids = store.collect_subtree_ids(&a).await?;
                let version = store.get_node(&a).await?.expect("a exists").version;
                let outcome = store
                    .delete_subtree_atomic(
                        &a,
                        version,
                        &subtree_ids,
                        None,
                        None,
                        crate::db::WriteContext::default(),
                    )
                    .await?;
                anyhow::Ok((a, b, subtree_ids, outcome, store.node_exists(&ids[1]).await?))
            });
            let _ = done_tx.send(outcome);
        });

        let (a, b, subtree_ids, outcome, b_exists) = done_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the subtree walk must end on a has_child cycle")
            .unwrap();
        assert_eq!(
            subtree_ids,
            vec![a.clone(), b.clone()],
            "each node listed once"
        );
        let Ok(SubtreeDeleteOutcome::Deleted(deleted)) = outcome else {
            panic!("expected the cycle to be deleted, got {outcome:?}");
        };
        assert_eq!(deleted.len(), 2);
        assert!(!b_exists);
    }
}

#[cfg(test)]
mod case_folding_tests {
    //! A value the store compares case-insensitively is folded in Rust the
    //! way SQLite's `LOWER()` and `LIKE` fold the column it is compared
    //! against. Folded differently, a title with an uppercase non-ASCII
    //! letter never matches, even typed exactly as stored.

    use super::*;
    use crate::models::{NodeQuery, OrderBy};
    use serde_json::json;
    use tempfile::TempDir;

    async fn bare_store() -> Result<(Arc<SqliteStore>, TempDir)> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let store = Arc::new(SqliteStore::new(db_path).await?);
        Ok((store, temp_dir))
    }

    async fn make_titled(store: &SqliteStore, node_type: &str, title: &str) -> Result<String> {
        let mut node = Node::new(node_type.to_string(), title.to_string(), json!({}));
        node.title = Some(title.to_string());
        let id = node.id.clone();
        store.create_node(node, None, None).await?;
        Ok(id)
    }

    /// The mention picker and a title search find "Über uns" by what was
    /// typed, and an ASCII letter typed in either case still matches.
    #[tokio::test]
    async fn a_title_with_a_non_ascii_capital_matches_as_typed() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let id = make_titled(&store, "task", "Über uns").await?;

        for typed in ["Über", "ÜBER", "Über uns"] {
            let offered: Vec<String> = store
                .mention_autocomplete(typed, None)
                .await?
                .into_iter()
                .map(|n| n.id)
                .collect();
            assert_eq!(offered, vec![id.clone()], "mention picker, typed {typed:?}");

            let found: Vec<String> = store
                .query_nodes(NodeQuery {
                    title_contains: Some(typed.to_string()),
                    ..Default::default()
                })
                .await?
                .into_iter()
                .map(|n| n.id)
                .collect();
            assert_eq!(found, vec![id.clone()], "title search, typed {typed:?}");
        }
        Ok(())
    }

    /// A collection named with a non-ASCII capital is found by its name, one
    /// at a time and in a batch, keyed as a path segment looks it up. Every
    /// duplicate-name check goes through these lookups.
    #[tokio::test]
    async fn a_collection_name_with_a_non_ascii_capital_is_found_by_name() -> Result<()> {
        let (store, _t) = bare_store().await?;
        let id = make_titled(&store, "collection", "Équipe").await?;

        for name in ["Équipe", "ÉQUIPE"] {
            let found = store.get_collection_by_name(name).await?.map(|n| n.id);
            assert_eq!(found, Some(id.clone()), "by name {name:?}");

            let batch = store.get_collections_by_names(&[name.to_string()]).await?;
            assert_eq!(
                batch
                    .get(&crate::services::CollectionSegment::new(name).normalized_name)
                    .map(|n| n.id.clone()),
                Some(id.clone()),
                "in a batch, by name {name:?}: {:?}",
                batch.keys().collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    /// Ordering by content in Rust, where results from several statements
    /// are merged, puts nodes in the order the statement's `LOWER(content)`
    /// does.
    #[tokio::test]
    async fn merged_results_sort_by_content_as_the_statement_does() -> Result<()> {
        let (store, _t) = bare_store().await?;
        for title in ["éa", "Éb", "Zeta", "alpha"] {
            make_titled(&store, "task", title).await?;
        }
        for order_by in [OrderBy::ContentAsc, OrderBy::ContentDesc] {
            let from_sql: Vec<String> = store
                .query_nodes(NodeQuery {
                    node_type: Some("task".to_string()),
                    order_by: Some(order_by.clone()),
                    ..Default::default()
                })
                .await?
                .into_iter()
                .map(|n| n.content)
                .collect();
            let mut nodes = store
                .query_nodes(NodeQuery {
                    node_type: Some("task".to_string()),
                    ..Default::default()
                })
                .await?;
            SqliteStore::sort_nodes_by(&mut nodes, &order_by);
            let in_rust: Vec<String> = nodes.into_iter().map(|n| n.content).collect();
            assert_eq!(in_rust, from_sql, "{order_by:?}");
        }
        Ok(())
    }
}
