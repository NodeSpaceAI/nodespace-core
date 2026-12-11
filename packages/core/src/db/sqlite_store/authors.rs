//! `SqliteStore` methods: the `created_by` and `modified_by` links.
//!
//! Only core writes these edges, from the node service's transaction (see
//! `crate::extensions::WriteAuthor`). They are written here with their own
//! statements rather than through the generic relationship writes, which
//! refuse them ([`refuse_author_link`]): an author link touches no node row,
//! so it changes no node's version or modified time, and it emits no event,
//! so no Play reacts to it.
use super::*;
use crate::models::schema::{
    builtin_reverse_name, is_author_relationship, CREATED_BY_RELATIONSHIP, MODIFIED_BY_RELATIONSHIP,
};

/// A write that names an author relationship (`created_by`, `modified_by` or
/// either reverse name) through the generic relationship writes. The store
/// returns it inside its `anyhow::Error`; the service recovers it by type
/// (`NodeServiceError::from_store`) as an invalid update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorLinkRefused {
    /// The relationship name the write gave.
    pub relationship: String,
}

impl std::fmt::Display for AuthorLinkRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' is an author link: NodeSpace records who created and last modified a node \
             itself, and it cannot be added, changed or removed by hand",
            self.relationship
        )
    }
}

impl std::error::Error for AuthorLinkRefused {}

/// A fill of blank authors given an id that names no person node. The store
/// returns it inside its `anyhow::Error`; the service recovers it by type
/// (`NodeServiceError::from_store`) as an invalid update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotAPerson {
    /// The id the fill was given.
    pub id: String,
}

impl std::fmt::Display for NotAPerson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' is not a person node, so it cannot be the author of blank nodes",
            self.id
        )
    }
}

impl std::error::Error for NotAPerson {}

/// Refuses `rel_type` when it names an author relationship. Every generic
/// relationship write runs it before it stores anything.
pub(crate) fn refuse_author_link(rel_type: &str) -> Result<()> {
    if is_author_relationship(rel_type) {
        return Err(anyhow::Error::new(AuthorLinkRefused {
            relationship: rel_type.to_string(),
        }));
    }
    Ok(())
}

/// The predicate that `alias` is a person node: the author of a write is a
/// person, and an id that names anything else records nothing.
fn is_person(alias: &str) -> String {
    crate::db::schema::is_a_sql(
        &format!("{alias}.node_type"),
        &[crate::models::CoreNodeType::Person],
    )
}

/// Links `node_id` to `author` with `created_by`, unless it already has a
/// creator. Writes nothing when the node does not exist or the author is not
/// a person node.
static INSERT_CREATED_BY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "INSERT OR IGNORE INTO relationship \
         (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
         SELECT ?1, n.id, p.id, ?4, ?5, '{{}}', 1, ?6, ?6 FROM node n, node p \
         WHERE n.id = ?2 AND p.id = ?3 AND {} \
         AND NOT EXISTS (SELECT 1 FROM relationship WHERE in_node = ?2 AND relationship_type = ?4)",
        is_person("p")
    )
});

/// Removes `node_id`'s `modified_by` link to anyone other than `author`, when
/// `author` is a person node: a write by an author who is not leaves the last
/// one recorded.
static DELETE_OTHER_MODIFIED_BY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "DELETE FROM relationship \
         WHERE in_node = ?1 AND relationship_type = ?3 AND out_node <> ?2 \
         AND EXISTS (SELECT 1 FROM node p WHERE p.id = ?2 AND {})",
        is_person("p")
    )
});

/// Links `node_id` to `author` with `modified_by`, when `author` is a person
/// node. A link to the same author is kept as it is, so an edit by the person
/// who last modified the node changes nothing.
static INSERT_MODIFIED_BY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "INSERT OR IGNORE INTO relationship \
         (id, in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
         SELECT ?1, n.id, p.id, ?4, ?5, '{{}}', 1, ?6, ?6 FROM node n, node p \
         WHERE n.id = ?2 AND p.id = ?3 AND {}",
        is_person("p")
    )
});

impl SqliteStore {
    /// Records `author` as the author of a transaction's writes: each node in
    /// `created` is linked `created_by` (unless it has a creator already), and
    /// each node in `created` or `modified` is linked `modified_by`, replacing
    /// a link to anyone else. A node that no longer exists, or an author that
    /// is not a person node, gets no link.
    pub(crate) async fn record_authors_in_tx(
        tx: &Tx<'_>,
        author: &str,
        created: &[String],
        modified: &[String],
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();

        for node_id in created {
            Self::link_author(
                tx.conn(),
                &INSERT_CREATED_BY,
                CREATED_BY_RELATIONSHIP,
                node_id,
                author,
                &now,
            )
            .await?;
        }
        for node_id in created.iter().chain(modified) {
            Self::move_modified_by(tx.conn(), node_id, author, &now).await?;
        }
        Ok(())
    }

    /// Moves `node_id`'s `modified_by` link to `author` on `conn`, a
    /// connection inside the transaction that made the update.
    pub(crate) async fn move_modified_by(
        conn: &libsql::Connection,
        node_id: &str,
        author: &str,
        now: &str,
    ) -> Result<()> {
        conn.execute(
            &DELETE_OTHER_MODIFIED_BY,
            libsql::params![
                node_id.to_string(),
                author.to_string(),
                MODIFIED_BY_RELATIONSHIP
            ],
        )
        .await
        .context("Failed to replace modified_by")?;
        Self::link_author(
            conn,
            &INSERT_MODIFIED_BY,
            MODIFIED_BY_RELATIONSHIP,
            node_id,
            author,
            now,
        )
        .await
    }

    /// Records who made `node_id` and when, as the copy of the database it
    /// was replicated from recorded it: its `created_at` and `modified_at`
    /// become the ones given, and its `created_by` and `modified_by` links
    /// point at `created_by` and `modified_by`, replacing any other. Like
    /// every author link this changes no version and emits no event. The
    /// caller checks that both authors are person nodes; a link to an id that
    /// is not one is not written.
    pub(crate) async fn record_replicated_origin_in_tx(
        tx: &Tx<'_>,
        node_id: &str,
        created_by: &str,
        modified_by: &str,
        created_at: &str,
        modified_at: &str,
    ) -> Result<()> {
        tx.conn()
            .execute(
                "UPDATE node SET created_at = ?1, modified_at = ?2 WHERE id = ?3",
                libsql::params![
                    created_at.to_string(),
                    modified_at.to_string(),
                    node_id.to_string()
                ],
            )
            .await
            .context("Failed to keep the replicated times")?;
        tx.conn()
            .execute(
                "DELETE FROM relationship WHERE in_node = ?1 AND relationship_type = ?2 AND out_node <> ?3",
                libsql::params![
                    node_id.to_string(),
                    CREATED_BY_RELATIONSHIP,
                    created_by.to_string()
                ],
            )
            .await
            .context("Failed to replace created_by")?;
        let now = Utc::now().to_rfc3339();
        Self::link_author(
            tx.conn(),
            &INSERT_CREATED_BY,
            CREATED_BY_RELATIONSHIP,
            node_id,
            created_by,
            &now,
        )
        .await?;
        Self::move_modified_by(tx.conn(), node_id, modified_by, &now).await
    }

    async fn link_author(
        conn: &libsql::Connection,
        sql: &str,
        relationship: &'static str,
        node_id: &str,
        author: &str,
        now: &str,
    ) -> Result<()> {
        conn.execute(
            sql,
            libsql::params![
                uuid::Uuid::new_v4().to_string(),
                node_id.to_string(),
                author.to_string(),
                relationship,
                builtin_reverse_name(relationship),
                now.to_string()
            ],
        )
        .await
        .with_context(|| format!("Failed to write {relationship}"))?;
        Ok(())
    }
}

/// How many author links one fill wrote, for each relationship.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilledAuthors {
    /// Nodes newly linked `created_by`.
    pub created_by: u64,
    /// Nodes newly linked `modified_by`.
    pub modified_by: u64,
}

/// Links every node that has no `?2` link to the person `?1`, writing the
/// reverse name `?3` and the time `?4`. Built-in items are left blank, as
/// core's own seeding leaves them: a seeded tree, which is a root carrying
/// `_seed` provenance (a shipped play, saved query or skill, or a core
/// schema, whose context paths are reconciled as a seed) and every
/// `has_child` descendant of it; the database settings singleton `?5`; and
/// the local person, who holds the `has_role` edge to it. A core schema is
/// left out through the `_seed` that `NodeService::reconcile_core_context_paths`
/// writes on every open; a schema whose reconcile failed would be filled.
/// Each link's id is the column default, 32 hex characters.
const FILL_BLANK_AUTHOR: &str = "WITH RECURSIVE seeded(id) AS ( \
             SELECT id FROM node WHERE json_type(properties, '$._seed') IS NOT NULL \
             UNION \
             SELECT r.out_node FROM seeded s \
             CROSS JOIN relationship r \
               ON r.in_node = s.id AND r.relationship_type = 'has_child' \
         ) \
         INSERT OR IGNORE INTO relationship \
         (in_node, out_node, relationship_type, reverse_relationship_type, properties, version, created_at, modified_at) \
         SELECT n.id, ?1, ?2, ?3, '{}', 1, ?4, ?4 FROM node n \
         WHERE n.id NOT IN (SELECT id FROM seeded) \
           AND n.id <> ?5 \
           AND n.id NOT IN (SELECT in_node FROM relationship \
                             WHERE out_node = ?5 AND relationship_type = 'has_role') \
           AND NOT EXISTS (SELECT 1 FROM relationship a \
                            WHERE a.in_node = n.id AND a.relationship_type = ?2)";

impl SqliteStore {
    /// Links every node with a blank author to `person`, `created_by` and
    /// `modified_by` each on its own, in one transaction. A node that has an
    /// author keeps it. A built-in item stays blank, as core's own seeding
    /// leaves it: a seeded tree (core schemas included), the database
    /// settings singleton and the local person. Like every author link, the
    /// fill touches no node row and emits no event, so no version or
    /// modified time changes and no Play reacts. An archived node is filled
    /// like any other, since authorship is not participation. Run again, it
    /// finds nothing blank and writes nothing.
    ///
    /// Fails with [`NotAPerson`], writing nothing, when `person` is not a
    /// person node.
    pub async fn fill_blank_authors(&self, person: &str) -> Result<FilledAuthors> {
        let person = person.to_string();
        self.with_transaction(move |tx| {
            Box::pin(async move {
                let mut rows = tx
                    .conn()
                    .query(
                        &format!(
                            "SELECT 1 FROM node p WHERE p.id = ?1 AND {}",
                            is_person("p")
                        ),
                        libsql::params![person.clone()],
                    )
                    .await
                    .context("Failed to look up the person")?;
                if rows.next().await?.is_none() {
                    return Err(anyhow::Error::new(NotAPerson { id: person }));
                }

                let now = Utc::now().to_rfc3339();
                let settings = crate::services::node_service::DATABASE_SETTINGS_NODE_ID;
                let mut filled = FilledAuthors::default();
                for (relationship, count) in [
                    (CREATED_BY_RELATIONSHIP, &mut filled.created_by),
                    (MODIFIED_BY_RELATIONSHIP, &mut filled.modified_by),
                ] {
                    *count = tx
                        .conn()
                        .execute(
                            FILL_BLANK_AUTHOR,
                            libsql::params![
                                person.clone(),
                                relationship,
                                builtin_reverse_name(relationship),
                                now.clone(),
                                settings
                            ],
                        )
                        .await
                        .with_context(|| format!("Failed to fill {relationship}"))?;
                }
                Ok(filled)
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn fill_blank_author_seeded_walk_does_not_scan_idx_rel_type() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let store = SqliteStore::new(temp_dir.path().join("test.db")).await?;
        let mut rows = store
            .read()
            .await?
            .query(
                &format!("EXPLAIN QUERY PLAN {FILL_BLANK_AUTHOR}"),
                libsql::params![
                    "person-1".to_string(),
                    "created_by".to_string(),
                    "created".to_string(),
                    "2026-01-01T00:00:00Z".to_string(),
                    "settings".to_string(),
                ],
            )
            .await
            .context("Failed to run EXPLAIN QUERY PLAN for FILL_BLANK_AUTHOR")?;
        let mut detail = String::new();
        while let Some(row) = rows.next().await? {
            let d: String = row.get(3)?;
            detail.push_str(&d);
            detail.push(' ');
        }
        assert!(
            detail.contains("(in_node=?"),
            "FILL_BLANK_AUTHOR seeded walk must probe an index led by in_node; plan was: {detail}"
        );
        assert!(
            !detail.contains("idx_rel_type"),
            "FILL_BLANK_AUTHOR must not scan idx_rel_type; plan was: {detail}"
        );
        Ok(())
    }
}
