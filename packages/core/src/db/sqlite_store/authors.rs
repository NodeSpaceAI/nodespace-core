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
