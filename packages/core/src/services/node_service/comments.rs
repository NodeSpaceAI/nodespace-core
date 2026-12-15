//! Comments on a node and their replies.
//!
//! A comment is a root node of type `comment` with no children and exactly
//! one of two edges: a `comment_on` edge to the node it is on, or, for a
//! reply, a `reply_to` edge to the comment on a node it replies to. A reply
//! is never replied to, so a thread is one comment and a flat list of
//! replies. These operations are the only writers of a comment and of either
//! edge, so a comment is always on exactly one node or replies to exactly one
//! comment, and none of them changes the node commented on. A comment is
//! read only through its node ([`NodeService::get_comments`]): comments take
//! part in no default query, count, search or picker.

use super::crud::CreateAs;
use super::*;
use crate::extensions::ShownComment;
use crate::models::schema::CREATED_BY_RELATIONSHIP;
use crate::models::{CommentRange, CommentTarget, CommentThread, CoreNodeType, NodeReference};
use crate::utils::QuoteSearch;
use futures::FutureExt;
use std::collections::HashMap;

/// How long a comments read waits for the build's
/// [`crate::extensions::CommentEditors`] before it locks nothing.
pub(crate) const COMMENT_EDITORS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How many comments are on a node and how many replies they have, as
/// [`NodeService::count_comments`] returns it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommentCount {
    pub comments: u64,
    pub replies: u64,
    /// How many of the comments are range comments whose highlight is lost.
    pub lost_highlights: u64,
}

/// Who created a node and who last modified it, on the copy of the
/// database a writer replicates it from: the ids of two person nodes, which
/// may be the same. See [`NodeService::create_replicated_comment`] and
/// [`NodeService::record_replicated_origin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicatedAuthors {
    pub created_by: String,
    pub modified_by: String,
}

/// A node's displayed text and where each of its range comments is
/// highlighted in it, as [`NodeService::get_highlights`] returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHighlights {
    /// What a reader sees of the node's content; `None` when the app does
    /// not show the node's type as inline markdown.
    pub displayed_text: Option<String>,
    /// Each range comment on the node, oldest first and then by id.
    pub highlights: Vec<CommentHighlight>,
}

/// One range comment's stored range and where it is drawn now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentHighlight {
    pub comment_id: String,
    /// The range as stored when the comment was made.
    pub range: CommentRange,
    /// Where it is drawn now; `None` when the highlight is lost.
    pub highlight: Option<CommentRange>,
}

/// Where a new comment on part of a node is: a range of its displayed text
/// as selected, or the only occurrence of a quote in that text. A comment
/// on the whole node has none.
enum Anchor {
    Range(CommentRange),
    Quote(String),
}

impl NodeService {
    /// Add a comment with `content` to `target_id`: on the whole node, or on
    /// `range` of its displayed text, as a person selected it. A range that
    /// starts or ends inside a formatting unit (bold, italic, strikethrough,
    /// a link or a code span) is widened to cover it, and the widened range
    /// is stored with the text it covers as its quote. The comment and its
    /// `comment_on` edge are written in one transaction; the target is not
    /// changed. Returns the comment's id.
    ///
    /// Refused when the target does not exist, or is a chat, a chat message,
    /// a comment or a reply; and, for a range, when the app does not show the
    /// target's type as inline markdown or its displayed text from `start` to
    /// `end` is not `quote`.
    pub async fn create_comment(
        &self,
        target_id: &str,
        content: &str,
        range: Option<CommentRange>,
    ) -> Result<String, NodeServiceError> {
        let anchor = range.map(Anchor::Range);
        self.create_anchored_comment(target_id, content, anchor)
            .await
    }

    /// Add a comment with `content` on the part of `target_id`'s displayed
    /// text that `quote` covers, storing its start, end and quote. Refused,
    /// saying which, when the quote does not occur in the displayed text or
    /// occurs more than once, and wherever [`Self::create_comment`] refuses
    /// a range.
    pub async fn create_comment_by_quote(
        &self,
        target_id: &str,
        content: &str,
        quote: &str,
    ) -> Result<String, NodeServiceError> {
        self.create_anchored_comment(target_id, content, Some(Anchor::Quote(quote.to_string())))
            .await
    }

    async fn create_anchored_comment(
        &self,
        target_id: &str,
        content: &str,
        anchor: Option<Anchor>,
    ) -> Result<String, NodeServiceError> {
        let comment = Node::new(
            CoreNodeType::Comment.as_str().to_string(),
            content.to_string(),
            serde_json::json!({}),
        );
        let service = self.clone();
        let target_id = target_id.to_string();
        let comment_id = self
            .with_transaction(move |tx| {
                Box::pin(async move {
                    // A date page exists before anything is written to it; a
                    // comment on one creates it, as any link to it does.
                    service.ensure_date_exists_in_tx(tx, &target_id).await?;
                    let target = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), &target_id)
                        .await
                        .map_err(NodeServiceError::from_store)?
                        .ok_or_else(|| NodeServiceError::node_not_found(&target_id))?;
                    let accepts = crate::db::SqliteStore::accepts_comments_in_tx(
                        tx.store_tx(),
                        &target.node_type,
                    )
                    .await
                    .map_err(NodeServiceError::from_store)?;
                    if !accepts {
                        return Err(NodeServiceError::invalid_update(format!(
                        "Node '{target_id}' is a '{}' node, which takes no comments: a chat, a \
                         chat message, a comment and a reply cannot be commented on",
                        target.node_type
                    )));
                    }
                    let edge_data = match anchored_range(tx.store_tx(), &target, anchor).await? {
                        Some(range) => serde_json::to_value(range).map_err(|e| {
                            NodeServiceError::invalid_update(format!("Invalid comment range: {e}"))
                        })?,
                        None => serde_json::json!({}),
                    };
                    let created = service
                        .insert_node_in_tx(tx, comment, true, CreateAs::Comment)
                        .await?;
                    service
                        .create_comment_on_in_tx(tx, &created.id, &target_id, edge_data)
                        .await?;
                    // The rules read the comment with its `comment_on` edge.
                    service
                        .dispatch_creation_rules_after_edges_in_tx(tx, &created)
                        .await?;
                    Ok(created.id)
                })
            })
            .await?;
        // A link in the comment is one of the places the linked node is
        // mentioned, as for any other node created with content.
        self.sync_created_mentions(&comment_id, content).await;
        Ok(comment_id)
    }

    /// Create a comment made on another copy of this database, with its
    /// `comment_on` edge to `target_id` carrying `link`, the edge's fields as
    /// that copy stored them: none for a comment on the whole node, or its
    /// `start`, `end` and `quote`. For a writer that replicates a database
    /// between devices, which receives a comment whole and cannot make it
    /// again through [`Self::create_comment`]: `comment` keeps the id,
    /// content, properties, version, `created_at` and `modified_at` it was
    /// made with, so comments order by when they were written, and it is
    /// linked `created_by` and `modified_by` to `authors`, so a comment is
    /// never stored without its author. A range
    /// is stored as it was drawn on the other copy, not drawn again on this
    /// copy's text (a range whose text differs here shows as a lost
    /// highlight, as it would after an edit). The comment and its edge are
    /// written in one transaction, so a comment is never stored without the
    /// node it is on. Returns the comment's id.
    ///
    /// Every check of a new comment holds, but the one that only the comment
    /// operations create a comment: refused when `comment` is not a comment
    /// or a node with its id exists, when the target does not exist or takes
    /// no comments, when `link` is not a range (a start, an end and a quote,
    /// the start not after the end) or names a field `comment_on` does not
    /// declare, and wherever a create of the comment's type is refused. Refused
    /// too, as [`NodeServiceError::NodeNotFound`], when an author is not on
    /// this copy yet, and as an invalid update when an author is not a
    /// person. It writes as [`Self::replicating`] does, so the receiving
    /// user is not recorded over the authors given, whatever the caller's
    /// write context.
    pub async fn create_replicated_comment(
        &self,
        comment: Node,
        target_id: &str,
        link: serde_json::Value,
        authors: ReplicatedAuthors,
    ) -> Result<String, NodeServiceError> {
        if !self
            .type_is_a(&comment.node_type, CoreNodeType::Comment)
            .await?
        {
            return Err(NodeServiceError::invalid_update(format!(
                "Node '{}' is a '{}' node, not a comment",
                comment.id, comment.node_type
            )));
        }
        if let Some(range) = comment_range(&comment.id, link.clone())
            .map_err(|e| NodeServiceError::invalid_update(e.to_string()))?
        {
            if range.start > range.end {
                return Err(NodeServiceError::invalid_update(format!(
                    "The range of comment '{}' starts at {} after it ends at {}",
                    comment.id, range.start, range.end
                )));
            }
        }
        let content = comment.content.clone();
        let service = self.replicating();
        let target_id = target_id.to_string();
        let comment_id = service
            .clone()
            .with_transaction(move |tx| {
                Box::pin(async move {
                    if crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), &comment.id)
                        .await
                        .map_err(NodeServiceError::from_store)?
                        .is_some()
                    {
                        return Err(NodeServiceError::invalid_update(format!(
                            "Node '{}' exists already: a replicated comment is created once",
                            comment.id
                        )));
                    }
                    service.ensure_date_exists_in_tx(tx, &target_id).await?;
                    let target = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), &target_id)
                        .await
                        .map_err(NodeServiceError::from_store)?
                        .ok_or_else(|| NodeServiceError::node_not_found(&target_id))?;
                    let accepts = crate::db::SqliteStore::accepts_comments_in_tx(
                        tx.store_tx(),
                        &target.node_type,
                    )
                    .await
                    .map_err(NodeServiceError::from_store)?;
                    if !accepts {
                        return Err(NodeServiceError::invalid_update(format!(
                            "Node '{target_id}' is a '{}' node, which takes no comments: a \
                             chat, a chat message, a comment and a reply cannot be commented on",
                            target.node_type
                        )));
                    }
                    let (created_at, modified_at) = (comment.created_at, comment.modified_at);
                    let created = service
                        .insert_node_in_tx(tx, comment, true, CreateAs::Comment)
                        .await?;
                    service
                        .create_comment_on_in_tx(tx, &created.id, &target_id, link)
                        .await?;
                    service
                        .record_replicated_origin_in_tx(
                            tx,
                            &created.id,
                            &authors,
                            created_at,
                            modified_at,
                        )
                        .await?;
                    service
                        .dispatch_creation_rules_after_edges_in_tx(tx, &created)
                        .await?;
                    Ok(created.id)
                })
            })
            .await?;
        self.sync_created_mentions(&comment_id, &content).await;
        Ok(comment_id)
    }

    /// Create a reply made on another copy of this database to its comment
    /// `comment_id`, as [`Self::create_replicated_comment`] creates a
    /// comment: `reply`, a comment, keeps its id, content, properties,
    /// version, `created_at` and `modified_at`, is linked to `authors`, and
    /// gets its `reply_to` edge to `comment_id`, in one transaction. Replies
    /// order by when they were written, so it needs no place among them.
    /// Refused wherever a reply would be (a `comment_id` that is a reply, or
    /// not a comment), when `reply` is not a comment, when a node with its id
    /// exists, and as [`NodeServiceError::NodeNotFound`] when the comment or
    /// an author is not on this copy yet. Writes as [`Self::replicating`]
    /// does.
    pub async fn create_replicated_reply(
        &self,
        reply: Node,
        comment_id: &str,
        authors: ReplicatedAuthors,
    ) -> Result<String, NodeServiceError> {
        if !self
            .type_is_a(&reply.node_type, CoreNodeType::Comment)
            .await?
        {
            return Err(NodeServiceError::invalid_update(format!(
                "Node '{}' is a '{}' node, not a comment, so it cannot be a reply",
                reply.id, reply.node_type
            )));
        }
        let content = reply.content.clone();
        let service = self.replicating();
        let comment_id = comment_id.to_string();
        let reply_id = service
            .clone()
            .with_transaction(move |tx| {
                Box::pin(async move {
                    if crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), &reply.id)
                        .await
                        .map_err(NodeServiceError::from_store)?
                        .is_some()
                    {
                        return Err(NodeServiceError::invalid_update(format!(
                            "Node '{}' exists already: a replicated reply is created once",
                            reply.id
                        )));
                    }
                    // A reply that arrives before its comment waits for it:
                    // the comment not being here is a missing node.
                    ensure_comment_on_a_node_in_tx(&service, tx, &comment_id).await?;
                    let (created_at, modified_at) = (reply.created_at, reply.modified_at);
                    let created = service
                        .insert_node_in_tx(tx, reply, true, CreateAs::Comment)
                        .await?;
                    service
                        .create_reply_to_in_tx(tx, &created.id, &comment_id)
                        .await?;
                    service
                        .record_replicated_origin_in_tx(
                            tx,
                            &created.id,
                            &authors,
                            created_at,
                            modified_at,
                        )
                        .await?;
                    service
                        .dispatch_creation_rules_after_edges_in_tx(tx, &created)
                        .await?;
                    Ok(created.id)
                })
            })
            .await?;
        self.sync_created_mentions(&reply_id, &content).await;
        Ok(reply_id)
    }

    /// Record who made the node `id` and when, as the copy of the database
    /// it was replicated from recorded it, after an edit from that copy is
    /// applied: its `created_at` and `modified_at` become the ones given and
    /// its `created_by` and `modified_by` links point at `authors`,
    /// replacing any other. For any node a writer replicates. Like every
    /// author link it changes no version and emits no event, so no Play
    /// reacts, and a reader that already holds the node (an open editor)
    /// keeps showing the time and author it read until it reads the node
    /// again. Refused as [`NodeServiceError::NodeNotFound`] when the node or
    /// an author is not on this copy, and as an invalid update when an
    /// author is not a person. Writes as [`Self::replicating`] does.
    pub async fn record_replicated_origin(
        &self,
        id: &str,
        authors: ReplicatedAuthors,
        created_at: chrono::DateTime<chrono::Utc>,
        modified_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), NodeServiceError> {
        let service = self.replicating();
        let id = id.to_string();
        service
            .clone()
            .with_transaction(move |tx| {
                Box::pin(async move {
                    crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), &id)
                        .await
                        .map_err(NodeServiceError::from_store)?
                        .ok_or_else(|| NodeServiceError::node_not_found(&id))?;
                    service
                        .record_replicated_origin_in_tx(tx, &id, &authors, created_at, modified_at)
                        .await
                })
            })
            .await
    }

    /// This service writing as a replicated create or edit must: core records
    /// no author of its own for the write (`WriteContext::skip_author_links`),
    /// whatever author the database's hook names, so the authors given are
    /// the ones kept. The caller's other rules are kept.
    fn replicating(&self) -> Self {
        self.with_write_context(crate::db::events::WriteContext {
            skip_author_links: true,
            ..self.write_context
        })
    }

    /// [`Self::record_replicated_origin`] inside `tx`, on a node that exists.
    async fn record_replicated_origin_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        id: &str,
        authors: &ReplicatedAuthors,
        created_at: chrono::DateTime<chrono::Utc>,
        modified_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), NodeServiceError> {
        for author in [&authors.created_by, &authors.modified_by] {
            let person = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), author)
                .await
                .map_err(NodeServiceError::from_store)?
                .ok_or_else(|| NodeServiceError::node_not_found(author))?;
            if !self
                .type_is_a(&person.node_type, CoreNodeType::Person)
                .await?
            {
                return Err(NodeServiceError::invalid_update(format!(
                    "'{author}' is a '{}' node, not a person, so it cannot be the author of '{id}'",
                    person.node_type
                )));
            }
        }
        crate::db::SqliteStore::record_replicated_origin_in_tx(
            tx.store_tx(),
            id,
            &authors.created_by,
            &authors.modified_by,
            &created_at.to_rfc3339(),
            &modified_at.to_rfc3339(),
        )
        .await
        .map_err(NodeServiceError::from_store)
    }

    /// Add a reply with `content` to the comment `comment_id`: a comment
    /// with a `reply_to` edge to it, written with the edge in one
    /// transaction, after its other replies. Returns the reply's id. Refused
    /// when `comment_id` does not exist, is not a comment, or is itself a
    /// reply.
    pub async fn reply_to_comment(
        &self,
        comment_id: &str,
        content: &str,
    ) -> Result<String, NodeServiceError> {
        let reply = Node::new(
            CoreNodeType::Comment.as_str().to_string(),
            content.to_string(),
            serde_json::json!({}),
        );
        let service = self.clone();
        let comment_id = comment_id.to_string();
        let reply_id = self
            .with_transaction(move |tx| {
                Box::pin(async move {
                    ensure_comment_on_a_node_in_tx(&service, tx, &comment_id).await?;
                    let created = service
                        .insert_node_in_tx(tx, reply, true, CreateAs::Comment)
                        .await?;
                    service
                        .create_reply_to_in_tx(tx, &created.id, &comment_id)
                        .await?;
                    service
                        .dispatch_creation_rules_after_edges_in_tx(tx, &created)
                        .await?;
                    Ok(created.id)
                })
            })
            .await?;
        self.sync_created_mentions(&reply_id, content).await;
        Ok(reply_id)
    }

    /// Replace the text of the comment `id`, a reply or not, at
    /// `expected_version` as any node edit is. Refused when `id` is not a
    /// comment.
    pub async fn edit_comment(
        &self,
        id: &str,
        expected_version: i64,
        content: &str,
    ) -> Result<Node, NodeServiceError> {
        self.ensure_comment(id).await?;
        self.update_node(
            id,
            expected_version,
            NodeUpdate {
                content: Some(content.to_string()),
                ..Default::default()
            },
        )
        .await
    }

    /// Delete the comment `id` at `expected_version`. A comment on a node
    /// goes with its replies; a reply goes alone. Refused when `id` is not a
    /// comment.
    pub async fn delete_comment(
        &self,
        id: &str,
        expected_version: i64,
    ) -> Result<crate::models::DeleteResult, NodeServiceError> {
        self.ensure_comment(id).await?;
        self.delete_node(id, expected_version).await
    }

    /// The comments on `node_id`, oldest first and then by id, each with its
    /// range and its replies in order.
    pub async fn get_comments(
        &self,
        node_id: &str,
    ) -> Result<Vec<CommentThread>, NodeServiceError> {
        let comments = self
            .store
            .get_comments_on(node_id)
            .await
            .map_err(NodeServiceError::from_store)?;
        self.threads_of(
            comments
                .into_iter()
                .map(|(comment, edge)| (comment, node_id.to_string(), edge))
                .collect(),
        )
        .await
    }

    /// The comments on `root_id` and on every node under it, each naming the
    /// node it is on, with its range and its replies in order: what a page
    /// shows of its comments. They come in outline order: those on `root_id`
    /// first, then those on each node under it depth first in sibling order;
    /// on one node, range comments before whole-node ones, then oldest
    /// first, then by id. The subtree is read in one query; nothing is
    /// written.
    pub async fn get_root_comments(
        &self,
        root_id: &str,
    ) -> Result<Vec<CommentThread>, NodeServiceError> {
        let comments = self
            .store
            .get_comments_under(root_id)
            .await
            .map_err(NodeServiceError::from_store)?;
        self.threads_of(comments).await
    }

    /// The thread of each comment, given with the node it is on and its
    /// `comment_on` edge's fields: its range, where that is drawn now, its
    /// replies and who wrote each. A target's displayed text is read once,
    /// at its first range comment.
    async fn threads_of(
        &self,
        comments: Vec<(Node, String, serde_json::Value)>,
    ) -> Result<Vec<CommentThread>, NodeServiceError> {
        let comment_ids: Vec<String> = comments.iter().map(|(c, _, _)| c.id.clone()).collect();
        let mut replies = self
            .store
            .get_replies_to(&comment_ids)
            .await
            .map_err(NodeServiceError::from_store)?;
        let mut threads = Vec::with_capacity(comments.len());
        let mut shown: HashMap<String, Shown> = HashMap::new();
        for (comment, target_id, edge) in comments {
            let range = comment_range(&comment.id, edge)?;
            let highlight = match &range {
                Some(range) => {
                    let target_shown = shown.entry(target_id.clone()).or_insert(Shown::Unread);
                    self.resolve(&target_id, target_shown, range).await?
                }
                None => None,
            };
            let replies = replies.remove(&comment.id).unwrap_or_default();
            threads.push(CommentThread {
                highlight_lost: range.is_some() && highlight.is_none(),
                comment,
                target_id,
                range,
                highlight,
                replies,
                authors: HashMap::new(),
                locked: Vec::new(),
            });
        }
        let written: Vec<String> = threads
            .iter()
            .flat_map(|thread| {
                std::iter::once(thread.comment.id.clone())
                    .chain(thread.replies.iter().map(|reply| reply.id.clone()))
            })
            .collect();
        let authors = self.creators_of(&written).await?;
        for thread in &mut threads {
            for id in
                std::iter::once(&thread.comment.id).chain(thread.replies.iter().map(|r| &r.id))
            {
                if let Some(author) = authors.get(id) {
                    thread.authors.insert(id.clone(), author.clone());
                }
            }
        }
        self.mark_locked(&mut threads).await;
        Ok(threads)
    }

    /// Marks in each thread the comment and the replies the person using the
    /// database may not change, as the build's
    /// [`crate::extensions::CommentEditors`] says; with none, nothing. A rule
    /// that panics or does not answer within [`COMMENT_EDITORS_TIMEOUT`]
    /// locks nothing, so the read still succeeds.
    async fn mark_locked(&self, threads: &mut [CommentThread]) {
        let Some(editors) = &self.comment_editors else {
            return;
        };
        if threads.is_empty() {
            return;
        }
        let shown = |node: &Node, thread: &CommentThread, reply_to: Option<&str>| ShownComment {
            id: node.id.clone(),
            author_id: thread.authors.get(&node.id).map(|a| a.id.clone()),
            node_id: thread.target_id.clone(),
            reply_to: reply_to.map(str::to_string),
        };
        let comments: Vec<ShownComment> = threads
            .iter()
            .flat_map(|thread| {
                std::iter::once(shown(&thread.comment, thread, None)).chain(
                    thread
                        .replies
                        .iter()
                        .map(|reply| shown(reply, thread, Some(&thread.comment.id))),
                )
            })
            .collect();
        let asked = std::panic::AssertUnwindSafe(editors.locked(self, &comments));
        let locked = match tokio::time::timeout(COMMENT_EDITORS_TIMEOUT, asked.catch_unwind()).await
        {
            Ok(Ok(locked)) => locked,
            Ok(Err(_)) => {
                tracing::warn!("the comment rule panicked; no comment is locked");
                return;
            }
            Err(_) => {
                tracing::warn!(
                    timeout = ?COMMENT_EDITORS_TIMEOUT,
                    "the comment rule did not answer in time; no comment is locked"
                );
                return;
            }
        };
        for thread in threads {
            thread.locked = std::iter::once(&thread.comment)
                .chain(&thread.replies)
                .filter(|node| locked.contains(&node.id))
                .map(|node| node.id.clone())
                .collect();
        }
    }

    /// The person each of `ids` was created by, read in one pass: a node with
    /// no `created_by`, or whose author is gone, is absent.
    async fn creators_of(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, NodeReference>, NodeServiceError> {
        let links = self
            .store
            .get_edge_targets_by_source(ids, CREATED_BY_RELATIONSHIP)
            .await
            .map_err(NodeServiceError::from_store)?;
        let mut person_ids: Vec<String> = links.values().flatten().cloned().collect();
        person_ids.sort();
        person_ids.dedup();
        let people = self
            .store
            .get_nodes_by_ids(&person_ids)
            .await
            .map_err(NodeServiceError::from_store)?;
        Ok(links
            .into_iter()
            .filter_map(|(id, targets)| {
                let person = targets.first().and_then(|target| people.get(target))?;
                Some((
                    id,
                    NodeReference {
                        id: person.id.clone(),
                        title: person.title.clone(),
                        node_type: person.node_type.clone(),
                    },
                ))
            })
            .collect())
    }

    /// How many comments are on `node_id` and how many replies they have,
    /// without reading their text: what a read of the node shows so a
    /// reader can tell whether fetching them is worth it.
    pub async fn count_comments(&self, node_id: &str) -> Result<CommentCount, NodeServiceError> {
        let (comments, replies) = self
            .store
            .count_comments_on(node_id)
            .await
            .map_err(NodeServiceError::from_store)?;
        // The node's text is read only when one of its comments has a range.
        let lost_highlights = if comments == 0 {
            0
        } else {
            self.resolve_highlights(node_id, &mut Shown::Unread)
                .await?
                .iter()
                .filter(|h| h.highlight.is_none())
                .count() as u64
        };
        Ok(CommentCount {
            comments,
            replies,
            lost_highlights,
        })
    }

    /// `node_id`'s displayed text and where each of its range comments is
    /// highlighted in it now. Worked out on each read; nothing is written.
    pub async fn get_highlights(&self, node_id: &str) -> Result<NodeHighlights, NodeServiceError> {
        let mut shown = Shown::Unread;
        let highlights = self.resolve_highlights(node_id, &mut shown).await?;
        let displayed_text = match shown {
            Shown::Read(text) => text,
            Shown::Unread => self.displayed_text_of(node_id).await?,
        };
        Ok(NodeHighlights {
            displayed_text,
            highlights,
        })
    }

    /// Each range comment on `node_id` with where it is drawn now, reading
    /// the node's displayed text into `shown` at the first range comment.
    async fn resolve_highlights(
        &self,
        node_id: &str,
        shown: &mut Shown,
    ) -> Result<Vec<CommentHighlight>, NodeServiceError> {
        let comments = self
            .store
            .get_comments_on(node_id)
            .await
            .map_err(NodeServiceError::from_store)?;
        let mut highlights = Vec::new();
        for (comment, edge) in comments {
            if let Some(range) = comment_range(&comment.id, edge)? {
                let highlight = self.resolve(node_id, shown, &range).await?;
                highlights.push(CommentHighlight {
                    comment_id: comment.id,
                    range,
                    highlight,
                });
            }
        }
        Ok(highlights)
    }

    /// What a reader sees of `node_id`'s content: `None` when the node is
    /// gone or the app does not show its type as inline markdown.
    pub async fn displayed_text_of(
        &self,
        node_id: &str,
    ) -> Result<Option<String>, NodeServiceError> {
        let Some(node) = self.get_node(node_id).await? else {
            return Ok(None);
        };
        let core = self
            .store
            .core_type_of(&node.node_type)
            .await
            .map_err(NodeServiceError::from_store)?;
        Ok(crate::utils::displayed_text(core, &node.content))
    }

    /// Where `range` is drawn in `node_id`'s displayed text, read once into
    /// `shown` for all of a node's comments.
    async fn resolve(
        &self,
        node_id: &str,
        shown: &mut Shown,
        range: &CommentRange,
    ) -> Result<Option<CommentRange>, NodeServiceError> {
        if let Shown::Unread = shown {
            *shown = Shown::Read(self.displayed_text_of(node_id).await?);
        }
        Ok(match shown {
            Shown::Read(Some(text)) => crate::utils::resolve_highlight(text, range),
            Shown::Read(None) | Shown::Unread => None,
        })
    }

    /// Refuse a merge whose comments cannot move: `survivor_id` must exist,
    /// and take comments when the merged node has any.
    pub(crate) async fn ensure_comments_can_move(
        &self,
        node_id: &str,
        survivor_id: &str,
    ) -> Result<(), NodeServiceError> {
        if node_id == survivor_id {
            return Err(NodeServiceError::invalid_update(format!(
                "Node '{node_id}' cannot be merged into itself"
            )));
        }
        self.get_node(survivor_id)
            .await?
            .ok_or_else(|| NodeServiceError::node_not_found(survivor_id))?;
        let conn = self
            .store
            .read()
            .await
            .map_err(NodeServiceError::from_store)?;
        // The same check the delete repeats in its transaction.
        match crate::db::comment_move_refusal(conn.connection(), node_id, survivor_id)
            .await
            .map_err(NodeServiceError::from_store)?
        {
            Some(refusal) => Err(NodeServiceError::invalid_update(refusal)),
            None => Ok(()),
        }
    }

    /// Refuse `id` unless it is a comment, a reply or not: what a comment
    /// edit or delete checks first, and what a caller that holds a delete
    /// for confirmation checks before holding it.
    pub async fn ensure_comment(&self, id: &str) -> Result<(), NodeServiceError> {
        let node = self
            .get_node(id)
            .await?
            .ok_or_else(|| NodeServiceError::node_not_found(id))?;
        if self
            .type_is_a(&node.node_type, CoreNodeType::Comment)
            .await?
        {
            return Ok(());
        }
        Err(NodeServiceError::invalid_update(format!(
            "Node '{id}' is a '{}' node, not a comment",
            node.node_type
        )))
    }

    /// The comment on a node `id` is, or for a reply the comment it replies
    /// to, with the node that comment is on: where a link to a comment
    /// leads. Refused when `id` does not exist or is not a comment.
    pub async fn get_comment_target(&self, id: &str) -> Result<CommentTarget, NodeServiceError> {
        self.ensure_comment(id).await?;
        let comment_id = self
            .store
            .get_edge_targets_by_source(&[id.to_string()], crate::models::REPLY_TO)
            .await
            .map_err(NodeServiceError::from_store)?
            .remove(id)
            .and_then(|targets| targets.into_iter().next())
            .unwrap_or_else(|| id.to_string());
        let target_id = self
            .store
            .get_edge_targets_by_source(
                std::slice::from_ref(&comment_id),
                crate::models::COMMENT_ON,
            )
            .await
            .map_err(NodeServiceError::from_store)?
            .remove(&comment_id)
            .and_then(|targets| targets.into_iter().next())
            .ok_or_else(|| {
                NodeServiceError::query_failed(format!("Comment '{comment_id}' is on no node"))
            })?;
        Ok(CommentTarget {
            comment_id,
            target_id,
        })
    }
}

/// Refuse a reply to `comment_id` inside `tx` unless it is a comment on a
/// node: a missing comment is [`NodeServiceError::NodeNotFound`], and a node
/// that is not a comment, or a comment that is itself a reply, is refused.
async fn ensure_comment_on_a_node_in_tx(
    service: &NodeService,
    tx: &NodeServiceTx<'_>,
    comment_id: &str,
) -> Result<(), NodeServiceError> {
    let comment = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), comment_id)
        .await
        .map_err(NodeServiceError::from_store)?
        .ok_or_else(|| NodeServiceError::node_not_found(comment_id))?;
    if !service
        .type_is_a(&comment.node_type, CoreNodeType::Comment)
        .await?
    {
        return Err(NodeServiceError::invalid_update(format!(
            "Node '{comment_id}' is a '{}' node, not a comment: only a comment on a node is \
             replied to",
            comment.node_type
        )));
    }
    let on = crate::db::SqliteStore::get_relationship_edges_from_source_in_tx(
        tx.store_tx(),
        comment_id,
        crate::models::COMMENT_ON,
    )
    .await
    .map_err(NodeServiceError::from_store)?;
    if on.is_empty() {
        return Err(NodeServiceError::invalid_update(format!(
            "Comment '{comment_id}' is a reply: reply to the comment it replies to, as replies \
             are one flat list"
        )));
    }
    Ok(())
}

/// A node's displayed text, read at most once for all its comments.
enum Shown {
    Unread,
    Read(Option<String>),
}

/// The range a new comment on `target` covers: `None` for a comment on the
/// whole node, else the range checked or found in the target's displayed
/// text.
async fn anchored_range(
    tx: &crate::db::Tx<'_>,
    target: &Node,
    anchor: Option<Anchor>,
) -> Result<Option<CommentRange>, NodeServiceError> {
    let Some(anchor) = anchor else {
        return Ok(None);
    };
    let core = crate::db::SqliteStore::core_type_of_in_tx(tx, &target.node_type)
        .await
        .map_err(NodeServiceError::from_store)?;
    let id = &target.id;
    let Some(shown) = crate::utils::displayed_text_with_units(core, &target.content) else {
        return Err(NodeServiceError::invalid_update(format!(
            "Node '{id}' is a '{}' node, whose text is not shown as inline markdown, so a \
             comment cannot cover part of it: comment on the whole node instead",
            target.node_type
        )));
    };
    let crate::utils::DisplayedText { text: shown, units } = shown;
    match anchor {
        Anchor::Range(range) if range.quote.trim().is_empty() => {
            Err(NodeServiceError::invalid_update(format!(
                "The range {}..{} of node '{id}' covers no text, at most blank space: a \
                 comment on part of a node covers some of its text",
                range.start, range.end
            )))
        }
        Anchor::Range(range) => match crate::utils::text_between(&shown, range.start, range.end) {
            Some(text) if text == range.quote => {
                let (start, end) = crate::utils::widen_to_units(range.start, range.end, &units);
                // Units are ranges of the displayed text, so the widened range is one too.
                let quote = crate::utils::text_between(&shown, start, end)
                    .ok_or_else(|| {
                        NodeServiceError::invalid_update(format!(
                            "The range {}..{} of node '{id}' widened to {start}..{end}, which \
                             is not a range of its displayed text",
                            range.start, range.end
                        ))
                    })?
                    .to_string();
                Ok(Some(CommentRange { start, end, quote }))
            }
            found => Err(NodeServiceError::invalid_update(format!(
                "The range {}..{} of node '{id}' does not show the quote \"{}\"{}",
                range.start,
                range.end,
                range.quote,
                found.map_or_else(
                    || ": it is not a range of the node's displayed text".to_string(),
                    |text| format!(": it shows \"{text}\""),
                )
            ))),
        },
        Anchor::Quote(quote) => match crate::utils::find_quote(&shown, &quote) {
            QuoteSearch::Once(range) => Ok(Some(range)),
            QuoteSearch::Absent if quote.is_empty() => Err(NodeServiceError::invalid_update(
                "The quote is empty: quote the text the comment is on".to_string(),
            )),
            QuoteSearch::Absent => Err(NodeServiceError::invalid_update(format!(
                "The quote \"{quote}\" does not occur in the displayed text of node '{id}': \
                 quote the text as it reads, without markdown"
            ))),
            QuoteSearch::Repeated(times) => Err(NodeServiceError::invalid_update(format!(
                "The quote \"{quote}\" occurs {times} times in the displayed text of node \
                 '{id}': quote a longer passage that occurs once"
            ))),
        },
    }
}

/// A comment's range from its `comment_on` edge fields: `None` when it has
/// none, as a comment on the whole node.
fn comment_range(
    comment_id: &str,
    edge: serde_json::Value,
) -> Result<Option<CommentRange>, NodeServiceError> {
    if edge.as_object().is_none_or(|fields| fields.is_empty()) {
        return Ok(None);
    }
    serde_json::from_value(edge).map(Some).map_err(|e| {
        NodeServiceError::query_failed(format!(
            "The range of comment '{comment_id}' is not a start, an end and a quote: {e}"
        ))
    })
}

/// Refuse a merge of duplicates that would break a comment's rules, inside
/// the merge's transaction: neither node may be a comment or a reply, since
/// the merge re-points every edge and would hand a comment's `comment_on` or
/// replies to another node; and the loser's comments move only to a survivor
/// that takes comments.
pub(crate) async fn refuse_comment_merge_in_tx(
    tx: &crate::db::Tx<'_>,
    survivor_id: &str,
    loser_id: &str,
) -> Result<(), NodeServiceError> {
    for id in [survivor_id, loser_id] {
        let Some(node) = crate::db::SqliteStore::get_node_in_tx(tx, id)
            .await
            .map_err(NodeServiceError::from_store)?
        else {
            continue;
        };
        let core = crate::db::SqliteStore::core_type_of_in_tx(tx, &node.node_type)
            .await
            .map_err(NodeServiceError::from_store)?;
        if core.is_some_and(|c| c.is_a(CoreNodeType::Comment)) {
            return Err(NodeServiceError::invalid_update(format!(
                "Node '{id}' is a '{}' node: a comment is never merged, because the merge would \
                 move what belongs to it onto another node",
                node.node_type
            )));
        }
    }
    if let Some(refusal) = crate::db::comment_move_refusal(tx.conn(), loser_id, survivor_id)
        .await
        .map_err(NodeServiceError::from_store)?
    {
        return Err(NodeServiceError::invalid_update(refusal));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SqliteStore;
    use crate::models::NodeQuery;
    use crate::services::InsertPosition;
    use serde_json::json;
    use tempfile::TempDir;

    async fn service() -> (Arc<NodeService>, TempDir) {
        let tmp = TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let svc = Arc::new(NodeService::new(&mut store).await.unwrap());
        (svc, tmp)
    }

    async fn text(svc: &NodeService, content: &str, parent: Option<&str>) -> String {
        svc.create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: content.to_string(),
            parent_id: parent.map(str::to_string),
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap()
    }

    async fn version(svc: &NodeService, id: &str) -> i64 {
        svc.get_node(id).await.unwrap().unwrap().version
    }

    async fn exists(svc: &NodeService, id: &str) -> bool {
        svc.get_node(id).await.unwrap().is_some()
    }

    fn range(start: u64, end: u64, quote: &str) -> CommentRange {
        CommentRange {
            start,
            end,
            quote: quote.to_string(),
        }
    }

    fn comment_ids(threads: &[CommentThread]) -> Vec<String> {
        threads.iter().map(|t| t.comment.id.clone()).collect()
    }

    /// The ids of every comment stored, whatever node it is on, read from the
    /// table: every query surface leaves comments out.
    async fn all_comments(svc: &NodeService) -> Vec<String> {
        let conn = svc.store().read().await.unwrap();
        let mut rows = conn
            .query(
                "SELECT id FROM node WHERE node_type = 'comment' ORDER BY id",
                (),
            )
            .await
            .unwrap();
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            ids.push(row.get::<String>(0).unwrap());
        }
        ids
    }

    #[tokio::test]
    async fn a_comment_and_its_range_are_read_back_through_its_node_with_replies_in_order() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "the quick brown fox", None).await;
        let whole = svc
            .create_comment(&target, "whole node", None)
            .await
            .unwrap();
        let ranged = svc
            .create_comment(&target, "on a word", Some(range(4, 9, "quick")))
            .await
            .unwrap();
        let first = svc.reply_to_comment(&whole, "first reply").await.unwrap();
        let second = svc.reply_to_comment(&whole, "second reply").await.unwrap();

        let threads = svc.get_comments(&target).await.unwrap();
        // Oldest first, then by id.
        let mut expected: Vec<(String, String)> = threads
            .iter()
            .map(|t| (t.comment.created_at.to_rfc3339(), t.comment.id.clone()))
            .collect();
        expected.sort();
        assert_eq!(
            comment_ids(&threads),
            expected.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
        );
        let whole_thread = threads.iter().find(|t| t.comment.id == whole).unwrap();
        assert_eq!(whole_thread.range, None);
        assert_eq!(whole_thread.comment.content, "whole node");
        assert_eq!(
            whole_thread
                .replies
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec![first.as_str(), second.as_str()]
        );
        let ranged_thread = threads.iter().find(|t| t.comment.id == ranged).unwrap();
        assert_eq!(ranged_thread.range, Some(range(4, 9, "quick")));
        assert!(ranged_thread.replies.is_empty());
        // A comment is a root.
        assert!(svc.get_parent(&whole).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_roots_comments_are_those_on_it_and_on_every_node_under_it() {
        let (svc, _tmp) = service().await;
        let root = text(&svc, "the page", None).await;
        let child = text(&svc, "a child", Some(&root)).await;
        let grandchild = text(&svc, "the quick fox", Some(&child)).await;
        let other = text(&svc, "another page", None).await;
        let other_child = text(&svc, "its child", Some(&other)).await;

        let on_grandchild = svc
            .create_comment(&grandchild, "on a word", Some(range(4, 9, "quick")))
            .await
            .unwrap();
        let on_root = svc
            .create_comment(&root, "on the page", None)
            .await
            .unwrap();
        let on_child = svc
            .create_comment(&child, "on the child", None)
            .await
            .unwrap();
        svc.create_comment(&other, "elsewhere", None).await.unwrap();
        svc.create_comment(&other_child, "elsewhere too", None)
            .await
            .unwrap();
        let first = svc.reply_to_comment(&on_grandchild, "first").await.unwrap();
        let second = svc
            .reply_to_comment(&on_grandchild, "second")
            .await
            .unwrap();

        let threads = svc.get_root_comments(&root).await.unwrap();
        let thread = |id: &str| threads.iter().find(|t| t.comment.id == id).unwrap();

        assert_eq!(
            comment_ids(&threads),
            vec![on_root.clone(), on_child.clone(), on_grandchild.clone()],
            "only the comments on the root and the nodes under it, in outline order"
        );
        assert_eq!(thread(&on_root).target_id, root);
        assert_eq!(thread(&on_child).target_id, child);
        assert_eq!(thread(&on_grandchild).target_id, grandchild);
        assert_eq!(
            thread(&on_grandchild)
                .replies
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec![first.as_str(), second.as_str()]
        );
        assert_eq!(thread(&on_grandchild).range, Some(range(4, 9, "quick")));
        assert_eq!(thread(&on_grandchild).highlight, Some(range(4, 9, "quick")));

        // The same threads the per-node read gives, each naming its node.
        for node in [&root, &child, &grandchild] {
            let on_node = svc.get_comments(node).await.unwrap();
            assert!(on_node.iter().all(|t| &t.target_id == node));
            for per_node in on_node {
                assert_eq!(thread(&per_node.comment.id), &per_node);
            }
        }

        // A node under a page reads only its own subtree's comments, and a
        // reply has none under it.
        assert_eq!(
            comment_ids(&svc.get_root_comments(&child).await.unwrap()),
            vec![on_child.clone(), on_grandchild.clone()]
        );
        assert!(svc.get_root_comments(&first).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn every_comment_on_a_page_carries_all_its_replies_in_order() {
        let (svc, _tmp) = service().await;
        let root = text(&svc, "the page", None).await;
        let child = text(&svc, "a child", Some(&root)).await;
        let mut expected: HashMap<String, Vec<String>> = HashMap::new();
        for (target, replies) in [(&root, 3), (&root, 0), (&child, 2), (&child, 1)] {
            let comment = svc.create_comment(target, "a note", None).await.unwrap();
            let mut ids = Vec::new();
            for n in 0..replies {
                ids.push(
                    svc.reply_to_comment(&comment, &format!("reply {n}"))
                        .await
                        .unwrap(),
                );
            }
            expected.insert(comment, ids);
        }

        let threads = svc.get_root_comments(&root).await.unwrap();
        assert_eq!(threads.len(), 4);
        for thread in &threads {
            let replies: Vec<String> = thread.replies.iter().map(|r| r.id.clone()).collect();
            assert_eq!(replies, expected[&thread.comment.id]);
            // A reply is a comment, a root linked to its comment, never a
            // child of it.
            assert!(svc
                .get_children(&thread.comment.id)
                .await
                .unwrap()
                .is_empty());
            for reply in &thread.replies {
                assert_eq!(reply.node_type, "comment");
                assert!(svc.get_parent(&reply.id).await.unwrap().is_none());
                assert_eq!(
                    related(&svc, &reply.id, crate::models::REPLY_TO).await,
                    vec![thread.comment.id.clone()]
                );
                assert!(related(&svc, &reply.id, crate::models::COMMENT_ON)
                    .await
                    .is_empty());
            }
        }
    }

    #[tokio::test]
    async fn a_roots_comments_come_in_outline_order_and_range_comments_first_on_a_node() {
        let (svc, _tmp) = service().await;
        let root = text(&svc, "the page", None).await;
        // The second child is made first; the first child is made after it
        // and placed before it, so sibling order differs from creation order.
        let second_child = text(&svc, "second child", Some(&root)).await;
        let first_child = svc
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "first child".to_string(),
                parent_id: Some(root.clone()),
                position: crate::services::InsertPositionOwned::Beginning,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let grandchild = text(&svc, "under the first", Some(&first_child)).await;
        assert_eq!(
            svc.get_children(&root)
                .await
                .unwrap()
                .iter()
                .map(|n| n.id.clone())
                .collect::<Vec<_>>(),
            vec![first_child.clone(), second_child.clone()],
            "the later-made child is first among its siblings"
        );

        // The oldest comment is on the last node in the outline.
        let on_second = svc
            .create_comment(&second_child, "oldest", None)
            .await
            .unwrap();
        let on_grandchild = svc
            .create_comment(&grandchild, "on the grandchild", None)
            .await
            .unwrap();
        let first_whole = svc
            .create_comment(&first_child, "whole, older", None)
            .await
            .unwrap();
        let on_root = svc
            .create_comment(&root, "on the page", None)
            .await
            .unwrap();
        // Apart in time, so the two whole-node comments' order is by age.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let second_whole = svc
            .create_comment(&first_child, "whole, newer", None)
            .await
            .unwrap();
        let ranged = svc
            .create_comment_by_quote(&first_child, "on a word", "child")
            .await
            .unwrap();

        assert_eq!(
            comment_ids(&svc.get_root_comments(&root).await.unwrap()),
            vec![
                on_root,
                // On one node: range comments first, then oldest first.
                ranged,
                first_whole,
                second_whole,
                // Depth first: the first child's child before the second child.
                on_grandchild,
                on_second,
            ]
        );
    }

    #[tokio::test]
    async fn a_comment_or_a_reply_leads_to_the_comment_and_the_node_it_is_on() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "commented on", None).await;
        let comment = svc.create_comment(&target, "a note", None).await.unwrap();
        let reply = svc.reply_to_comment(&comment, "a reply").await.unwrap();
        let expected = CommentTarget {
            comment_id: comment.clone(),
            target_id: target.clone(),
        };

        assert_eq!(svc.get_comment_target(&comment).await.unwrap(), expected);
        assert_eq!(svc.get_comment_target(&reply).await.unwrap(), expected);
        assert!(matches!(
            svc.get_comment_target(&target).await,
            Err(NodeServiceError::InvalidUpdate(_))
        ));
        assert!(matches!(
            svc.get_comment_target("00000000-0000-0000-0000-000000000000")
                .await,
            Err(NodeServiceError::NodeNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn each_highlight_under_a_root_is_drawn_in_its_own_nodes_text() {
        let (svc, _tmp) = service().await;
        let root = text(&svc, "the quick fox", None).await;
        let child = text(&svc, "a slow quick dog", Some(&root)).await;
        svc.create_comment_by_quote(&root, "x", "quick")
            .await
            .unwrap();
        svc.create_comment_by_quote(&child, "y", "quick")
            .await
            .unwrap();
        svc.create_comment_by_quote(&child, "z", "dog")
            .await
            .unwrap();

        let threads = svc.get_root_comments(&root).await.unwrap();
        let highlight = |target: &str, quote: &str| {
            threads
                .iter()
                .find(|t| t.target_id == target && t.range.as_ref().unwrap().quote == quote)
                .unwrap()
                .highlight
                .clone()
        };
        assert_eq!(highlight(&root, "quick"), Some(range(4, 9, "quick")));
        assert_eq!(highlight(&child, "quick"), Some(range(7, 12, "quick")));
        assert_eq!(highlight(&child, "dog"), Some(range(13, 16, "dog")));
    }

    /// An author that answers one person for every database.
    struct Always(String);

    impl crate::extensions::WriteAuthor for Always {
        fn author(&self, _database: &std::path::Path) -> Option<String> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn each_comment_and_reply_carries_the_person_who_wrote_it_and_none_without_one() {
        let tmp = TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let plain = NodeService::new(&mut store).await.unwrap();
        let person = plain.get_local_person().await.unwrap().unwrap();
        let target = text(&plain, "commented on", None).await;
        // Written where no author is recorded.
        let unsigned = plain
            .create_comment(&target, "unsigned", None)
            .await
            .unwrap();
        drop(plain);

        let svc = NodeService::new_with_extensions(
            &mut store,
            &crate::extensions::DataExtensions::none()
                .write_author(Arc::new(Always(person.id.clone()))),
        )
        .await
        .unwrap();
        let signed = svc.create_comment(&target, "signed", None).await.unwrap();
        let reply = svc.reply_to_comment(&signed, "a reply").await.unwrap();
        let unsigned_reply = svc.reply_to_comment(&unsigned, "late").await.unwrap();

        let threads = svc.get_comments(&target).await.unwrap();
        let thread = |id: &str| threads.iter().find(|t| t.comment.id == id).unwrap();
        let author =
            |thread: &CommentThread, id: &str| thread.authors.get(id).map(|a| a.id.clone());

        assert_eq!(author(thread(&signed), &signed), Some(person.id.clone()));
        assert_eq!(author(thread(&signed), &reply), Some(person.id.clone()));
        assert_eq!(
            thread(&signed).authors[&signed].title,
            person.title,
            "the author is named as the person's title"
        );
        assert_eq!(author(thread(&unsigned), &unsigned), None);
        assert_eq!(
            author(thread(&unsigned), &unsigned_reply),
            Some(person.id.clone())
        );
    }

    /// A comment rule that locks the ids it was given and records what it
    /// was asked, each call's comments in order.
    struct Locks {
        ids: Vec<String>,
        asked: std::sync::Mutex<Vec<Vec<crate::extensions::ShownComment>>>,
    }

    #[async_trait::async_trait]
    impl crate::extensions::CommentEditors for Locks {
        async fn locked(
            &self,
            service: &NodeService,
            comments: &[crate::extensions::ShownComment],
        ) -> std::collections::HashSet<String> {
            // The rule may read the database it is asked about.
            assert!(service.get_node(&comments[0].id).await.unwrap().is_some());
            self.asked.lock().unwrap().push(comments.to_vec());
            self.ids.iter().cloned().collect()
        }
    }

    #[tokio::test]
    async fn the_comments_a_rule_locks_are_marked_on_their_threads_and_none_without_one() {
        let tmp = TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let plain = NodeService::new(&mut store).await.unwrap();
        let person = plain.get_local_person().await.unwrap().unwrap();
        let root = text(&plain, "the page", None).await;
        let child = text(&plain, "a node on it", Some(&root)).await;
        // Written where no author is recorded.
        let unsigned = plain.create_comment(&root, "unsigned", None).await.unwrap();
        drop(plain);

        let signing = NodeService::new_with_extensions(
            &mut store,
            &crate::extensions::DataExtensions::none()
                .write_author(Arc::new(Always(person.id.clone()))),
        )
        .await
        .unwrap();
        let signed = signing
            .create_comment(&child, "signed", None)
            .await
            .unwrap();
        let reply = signing.reply_to_comment(&signed, "a reply").await.unwrap();
        let other = signing
            .create_node(Node::new(
                "person".to_string(),
                String::new(),
                json!({ "person": { "first_name": "Grace" } }),
            ))
            .await
            .unwrap();
        drop(signing);
        // A reply written by a second person is reported with its own author.
        let other_signing = NodeService::new_with_extensions(
            &mut store,
            &crate::extensions::DataExtensions::none()
                .write_author(Arc::new(Always(other.clone()))),
        )
        .await
        .unwrap();
        let other_reply = other_signing
            .reply_to_comment(&signed, "another")
            .await
            .unwrap();
        drop(other_signing);

        // Core on its own locks nothing.
        let plain = NodeService::new(&mut store).await.unwrap();
        let threads = plain.get_root_comments(&root).await.unwrap();
        assert_eq!(threads.len(), 2);
        assert!(threads.iter().all(|t| t.locked.is_empty()), "{threads:?}");
        drop(plain);

        let rule = Arc::new(Locks {
            ids: vec![
                unsigned.clone(),
                other_reply.clone(),
                "not-shown".to_string(),
            ],
            asked: Default::default(),
        });
        let svc = NodeService::new_with_extensions(
            &mut store,
            &crate::extensions::DataExtensions::none().comment_editors(rule.clone()),
        )
        .await
        .unwrap();

        let threads = svc.get_root_comments(&root).await.unwrap();
        let locked = |id: &str| {
            threads
                .iter()
                .find(|t| t.comment.id == id)
                .unwrap()
                .locked
                .clone()
        };
        assert_eq!(locked(&unsigned), vec![unsigned.clone()]);
        assert_eq!(locked(&signed), vec![other_reply.clone()]);

        let shown = |id: &str, author: Option<&str>, node: &str, reply_to: Option<&str>| {
            crate::extensions::ShownComment {
                id: id.to_string(),
                author_id: author.map(str::to_string),
                node_id: node.to_string(),
                reply_to: reply_to.map(str::to_string),
            }
        };
        let me = Some(person.id.as_str());
        assert_eq!(
            *rule.asked.lock().unwrap(),
            vec![vec![
                shown(&unsigned, None, &root, None),
                shown(&signed, me, &child, None),
                shown(&reply, me, &child, Some(&signed)),
                shown(&other_reply, Some(other.as_str()), &child, Some(&signed)),
            ]],
            "asked once, about every comment and reply with its author, its thread's node and \
             the comment a reply replies to"
        );

        // A node's own comments are marked the same way.
        let on_child = svc.get_comments(&child).await.unwrap();
        assert_eq!(on_child[0].locked, vec![other_reply.clone()]);
        // With nothing to read, the rule is not asked.
        let before = rule.asked.lock().unwrap().len();
        let bare = text(&svc, "no comments", None).await;
        assert!(svc.get_comments(&bare).await.unwrap().is_empty());
        assert_eq!(rule.asked.lock().unwrap().len(), before);
    }

    /// A comment rule that never answers in time, or panics.
    enum Broken {
        Slow,
        Panics,
    }

    #[async_trait::async_trait]
    impl crate::extensions::CommentEditors for Broken {
        async fn locked(
            &self,
            _service: &NodeService,
            comments: &[crate::extensions::ShownComment],
        ) -> std::collections::HashSet<String> {
            match self {
                Broken::Slow => {
                    tokio::time::sleep(COMMENT_EDITORS_TIMEOUT * 30).await;
                }
                Broken::Panics => panic!("the rule broke"),
            }
            comments.iter().map(|c| c.id.clone()).collect()
        }
    }

    #[tokio::test]
    async fn a_comment_rule_that_is_too_slow_or_panics_locks_nothing_and_the_read_succeeds() {
        for rule in [Broken::Slow, Broken::Panics] {
            let tmp = TempDir::new().unwrap();
            let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
            let svc = NodeService::new_with_extensions(
                &mut store,
                &crate::extensions::DataExtensions::none().comment_editors(Arc::new(rule)),
            )
            .await
            .unwrap();
            let target = text(&svc, "commented on", None).await;
            let comment = svc
                .create_comment(&target, "a comment", None)
                .await
                .unwrap();
            svc.reply_to_comment(&comment, "a reply").await.unwrap();

            let started = std::time::Instant::now();
            let threads = svc.get_comments(&target).await.unwrap();
            assert!(
                started.elapsed() < COMMENT_EDITORS_TIMEOUT * 5,
                "the read waited {:?}",
                started.elapsed()
            );
            assert_eq!(threads.len(), 1);
            assert!(threads[0].locked.is_empty(), "{:?}", threads[0].locked);
        }
    }

    #[tokio::test]
    async fn the_count_is_of_this_nodes_comments_and_their_replies_only() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "counted", None).await;
        let other = text(&svc, "elsewhere", None).await;
        // A child of the target is not a comment on it.
        text(&svc, "a child", Some(&target)).await;
        assert_eq!(
            svc.count_comments(&target).await.unwrap(),
            CommentCount::default()
        );

        let first = svc.create_comment(&target, "one", None).await.unwrap();
        let second = svc
            .create_comment(&target, "two", Some(range(0, 7, "counted")))
            .await
            .unwrap();
        svc.reply_to_comment(&first, "a").await.unwrap();
        svc.reply_to_comment(&first, "b").await.unwrap();
        svc.reply_to_comment(&second, "c").await.unwrap();
        let on_other = svc.create_comment(&other, "not here", None).await.unwrap();
        svc.reply_to_comment(&on_other, "nor here").await.unwrap();

        assert_eq!(
            svc.count_comments(&target).await.unwrap(),
            CommentCount {
                comments: 2,
                replies: 3,
                lost_highlights: 0
            }
        );
        assert_eq!(
            svc.count_comments(&other).await.unwrap(),
            CommentCount {
                comments: 1,
                replies: 1,
                lost_highlights: 0
            }
        );
    }

    #[tokio::test]
    async fn the_comment_operations_never_change_the_node_commented_on() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "unchanged", None).await;
        let before = svc.get_node(&target).await.unwrap().unwrap();

        let comment = svc
            .create_comment(&target, "a note", Some(range(0, 9, "unchanged")))
            .await
            .unwrap();
        let reply = svc.reply_to_comment(&comment, "a reply").await.unwrap();
        let edited = svc
            .edit_comment(&comment, version(&svc, &comment).await, "an edited note")
            .await
            .unwrap();
        assert_eq!(edited.content, "an edited note");
        svc.edit_comment(&reply, version(&svc, &reply).await, "an edited reply")
            .await
            .unwrap();
        svc.delete_comment(&reply, version(&svc, &reply).await)
            .await
            .unwrap();
        svc.delete_comment(&comment, version(&svc, &comment).await)
            .await
            .unwrap();

        let after = svc.get_node(&target).await.unwrap().unwrap();
        assert_eq!(after.content, before.content);
        assert_eq!(after.version, before.version);
        assert_eq!(after.modified_at, before.modified_at);
    }

    #[tokio::test]
    async fn the_structure_of_comments_and_replies_is_refused_when_broken() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let other = text(&svc, "other", None).await;
        let comment = svc.create_comment(&target, "comment", None).await.unwrap();
        let reply = svc.reply_to_comment(&comment, "reply").await.unwrap();

        // A comment with neither edge: created alone, at the root or under a
        // node, through the single and the batch create.
        for parent in [None, Some(other.clone())] {
            let alone = svc
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "comment".to_string(),
                    content: "orphan".to_string(),
                    parent_id: parent,
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await;
            assert!(alone.is_err(), "a comment created alone was accepted");
        }
        let batch = svc
            .bulk_create(vec![Node::new(
                "comment".to_string(),
                "orphan".to_string(),
                json!({}),
            )])
            .await;
        assert!(batch.is_err(), "a comment created in a batch was accepted");

        // A comment, a reply or not, under another node.
        for id in [&comment, &reply] {
            let moved = svc
                .move_node(
                    id,
                    version(&svc, id).await,
                    Some(&other),
                    InsertPosition::End,
                )
                .await;
            assert!(
                moved.is_err(),
                "comment {id} moved under a node was accepted"
            );
        }

        // Both edges on one comment: a reply given comment_on, a comment
        // given reply_to, through the generic path and the one writer.
        let linked = svc
            .create_relationship(&reply, crate::models::COMMENT_ON, &target, json!({}))
            .await;
        assert!(linked.is_err(), "a reply's comment_on was accepted");
        let second = svc.create_comment(&other, "second", None).await.unwrap();
        let replying = svc
            .create_relationship(&second, crate::models::REPLY_TO, &comment, json!({}))
            .await;
        assert!(replying.is_err(), "a comment's reply_to was accepted");
        for (source, name, to) in [
            (&reply, crate::models::COMMENT_ON, &target),
            (&second, crate::models::REPLY_TO, &comment),
            (&comment, crate::models::COMMENT_ON, &other),
            (&reply, crate::models::REPLY_TO, &second),
        ] {
            let svc2 = svc.clone();
            let (source, name, to) = (source.clone(), name.to_string(), to.clone());
            let written = svc
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        svc2.create_comment_edge_in_tx(tx, &source, &name, &to, json!({}))
                            .await
                            .map(|_| ())
                    })
                })
                .await;
            let message = written
                .expect_err("a second comment edge was accepted")
                .to_string();
            assert!(message.contains("never both"), "{message}");
        }

        // A reply to something that is not a comment on a node.
        assert!(svc.reply_to_comment(&other, "stray").await.is_err());
        let nested = svc.reply_to_comment(&reply, "nested").await;
        let message = nested
            .expect_err("a reply to a reply was accepted")
            .to_string();
        assert!(message.contains("is a reply"), "{message}");
        assert!(matches!(
            svc.reply_to_comment("00000000-0000-0000-0000-000000000000", "x")
                .await,
            Err(NodeServiceError::NodeNotFound { .. })
        ));

        // A child of a comment or of a reply, created or moved there.
        for parent in [&comment, &reply] {
            let child = svc
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: "nested".to_string(),
                    parent_id: Some(parent.clone()),
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await;
            let message = child
                .expect_err("a child of a comment was accepted")
                .to_string();
            assert!(message.contains("comment"), "{message}");
            let moved = svc
                .move_node(
                    &other,
                    version(&svc, &other).await,
                    Some(parent),
                    InsertPosition::End,
                )
                .await;
            assert!(
                moved.is_err(),
                "a node moved under comment {parent} was accepted"
            );
        }

        // None is made from another node or turned into one.
        for (id, into) in [(&other, "comment"), (&comment, "text"), (&reply, "text")] {
            let retyped = svc
                .update_node(
                    id,
                    version(&svc, id).await,
                    NodeUpdate {
                        node_type: Some(into.to_string()),
                        ..Default::default()
                    },
                )
                .await;
            assert!(retyped.is_err(), "{id} retyped to {into} was accepted");
        }

        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![comment]);
        assert_eq!(threads[0].replies.len(), 1);
        assert_eq!(
            comment_ids(&svc.get_comments(&other).await.unwrap()),
            vec![second]
        );
    }

    #[tokio::test]
    async fn a_comment_and_its_comment_on_are_written_together_or_not_at_all() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let comment = svc.create_comment(&target, "comment", None).await.unwrap();
        let reply = svc.reply_to_comment(&comment, "reply").await.unwrap();
        let before = all_comments(&svc).await.len();

        // A missing target, a comment and a reply: refused, and no comment
        // is left behind without its edge.
        for refused in ["no-such-node", comment.as_str(), reply.as_str()] {
            assert!(
                svc.create_comment(refused, "refused", None).await.is_err(),
                "a comment on {refused} was accepted"
            );
        }
        assert_eq!(all_comments(&svc).await.len(), before);
    }

    #[tokio::test]
    async fn a_chat_and_a_chat_message_take_no_comments() {
        let (svc, _tmp) = service().await;
        let chat = svc
            .create_node(Node::new(
                "ai-chat-native".to_string(),
                "A chat".to_string(),
                json!({ "agent": "nodespace" }),
            ))
            .await
            .unwrap();
        let before = all_comments(&svc).await.len();
        assert!(svc.create_comment(&chat, "refused", None).await.is_err());
        assert_eq!(all_comments(&svc).await.len(), before);
    }

    #[tokio::test]
    async fn comment_on_declares_optional_start_end_and_quote() {
        let (svc, _tmp) = service().await;
        let schema = svc.get_schema_node("comment").await.unwrap().unwrap();
        let comment_on = schema
            .relationships
            .iter()
            .find(|r| r.name == crate::models::COMMENT_ON)
            .expect("comment declares comment_on");
        assert_eq!(comment_on.target_type, None);
        assert_eq!(
            comment_on.cardinality,
            crate::models::schema::RelationshipCardinality::One
        );
        // Neither edge is required alone: a comment holds exactly one of
        // the two, which only the comment operations write.
        assert_eq!(comment_on.required, Some(false));
        let fields: Vec<(&str, Option<bool>)> = comment_on
            .edge_fields
            .as_deref()
            .unwrap()
            .iter()
            .map(|f| (f.name.as_str(), f.required))
            .collect();
        assert_eq!(
            fields,
            vec![
                ("start", Some(false)),
                ("end", Some(false)),
                ("quote", Some(false))
            ]
        );
        let reply_to = schema
            .relationships
            .iter()
            .find(|r| r.name == crate::models::REPLY_TO)
            .expect("comment declares reply_to");
        assert_eq!(reply_to.target_type.as_deref(), Some("comment"));
        assert_eq!(
            reply_to.cardinality,
            crate::models::schema::RelationshipCardinality::One
        );
        assert_eq!(reply_to.required, Some(false));
        assert_eq!(reply_to.edge_fields, None);
        assert!(svc
            .get_schema_node("comment-reply")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn the_generic_relationship_path_refuses_comment_on() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let other = text(&svc, "other", None).await;
        let comment = svc.create_comment(&target, "comment", None).await.unwrap();

        // Created from a type that declares its own comment_on, so the edge
        // would read as a comment on the target.
        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "note",
                "fields": [],
                "relationships": [{
                    "name": crate::models::COMMENT_ON,
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": "notes",
                    "reverseCardinality": "many"
                }]
            }),
        )
        .await
        .expect("note schema");
        let note = svc
            .create_node(Node::new(
                "note".to_string(),
                "a note".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        assert!(svc
            .create_relationship(&note, crate::models::COMMENT_ON, &target, json!({}))
            .await
            .is_err());

        // Moved (a second edge would replace the first) or removed.
        assert!(svc
            .create_relationship(&comment, crate::models::COMMENT_ON, &other, json!({}))
            .await
            .is_err());
        assert!(svc
            .delete_relationship(&comment, crate::models::COMMENT_ON, &target)
            .await
            .is_err());
        assert!(svc
            .update_relationship_properties(
                &comment,
                crate::models::COMMENT_ON,
                &target,
                json!({"start": 0, "end": 1, "quote": "t"}),
            )
            .await
            .is_err());
        // Through the ops layer the CLI and the agent call too.
        assert!(crate::ops::rel_ops::create_relationship(
            &svc,
            crate::ops::rel_ops::CreateRelInput {
                source_id: comment.clone(),
                relationship_name: crate::models::COMMENT_ON.to_string(),
                target_id: other.clone(),
                edge_data: None,
            },
        )
        .await
        .is_err());

        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![comment]);
        assert_eq!(threads[0].range, None);
        assert!(svc.get_comments(&other).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn comments_and_replies_stay_out_of_queries_counts_the_picker_and_relationship_panels() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "zebra target", None).await;
        let comment = svc
            .create_comment(&target, "zebra comment", None)
            .await
            .unwrap();
        let reply = svc.reply_to_comment(&comment, "zebra reply").await.unwrap();
        let thread = [comment.as_str(), reply.as_str()];

        let listed = svc.query_nodes_simple(NodeQuery::default()).await.unwrap();
        assert!(listed.iter().any(|n| n.id == target));
        assert!(!listed.iter().any(|n| thread.contains(&n.id.as_str())));

        let found = svc
            .query_nodes_simple(NodeQuery::content_contains("zebra".to_string()))
            .await
            .unwrap();
        assert_eq!(
            found.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec![target.as_str()]
        );
        assert_eq!(
            svc.count_nodes(NodeQuery::content_contains("zebra".to_string()))
                .await
                .unwrap(),
            1
        );
        let roots = svc.get_roots(None, None, false).await.unwrap();
        assert!(!roots.iter().any(|n| thread.contains(&n.id.as_str())));

        let picked = svc.mention_autocomplete("zebra", None).await.unwrap();
        assert!(!picked.iter().any(|n| thread.contains(&n.id.as_str())));

        let panel = crate::ops::rel_ops::get_node_relationships(&svc, &target)
            .await
            .unwrap();
        assert!(
            !panel
                .groups
                .iter()
                .flat_map(|g| g.related.iter())
                .any(|r| thread.contains(&r.id.as_str())),
            "a comment shows in the target's relationship panel"
        );
    }

    #[tokio::test]
    async fn deleting_a_comment_takes_its_replies_and_deleting_a_reply_takes_only_it() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let kept = svc.create_comment(&target, "kept", None).await.unwrap();
        let kept_reply = svc.reply_to_comment(&kept, "kept reply").await.unwrap();
        let gone_reply = svc.reply_to_comment(&kept, "gone reply").await.unwrap();
        let gone = svc.create_comment(&target, "gone", None).await.unwrap();
        let its_reply = svc.reply_to_comment(&gone, "its reply").await.unwrap();

        svc.delete_comment(&gone_reply, version(&svc, &gone_reply).await)
            .await
            .unwrap();
        assert!(!exists(&svc, &gone_reply).await);
        assert!(exists(&svc, &kept).await && exists(&svc, &kept_reply).await);

        svc.delete_comment(&gone, version(&svc, &gone).await)
            .await
            .unwrap();
        assert!(!exists(&svc, &gone).await && !exists(&svc, &its_reply).await);

        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![kept.clone()]);
        assert_eq!(threads[0].replies.len(), 1);

        // Only a comment or a reply is deleted through them.
        assert!(svc
            .delete_comment(&target, version(&svc, &target).await)
            .await
            .is_err());
        assert!(exists(&svc, &target).await);
    }

    /// A node with a comment and a reply under it, and a child with one of
    /// its own: `(node, child, [every comment and reply])`.
    async fn commented_subtree(svc: &NodeService) -> (String, String, Vec<String>) {
        let node = text(svc, "parent", None).await;
        let child = text(svc, "child", Some(&node)).await;
        let on_node = svc
            .create_comment(&node, "on the node", None)
            .await
            .unwrap();
        let reply = svc.reply_to_comment(&on_node, "reply").await.unwrap();
        let on_child = svc
            .create_comment(&child, "on the child", None)
            .await
            .unwrap();
        (node, child, vec![on_node, reply, on_child])
    }

    #[tokio::test]
    async fn deleting_a_subtree_deletes_the_comments_on_every_node_in_it() {
        let (svc, _tmp) = service().await;
        let bystander = text(&svc, "bystander", None).await;
        let survives = svc
            .create_comment(&bystander, "survives", None)
            .await
            .unwrap();
        let (node, child, thread) = commented_subtree(&svc).await;

        // The check that walks the subtree before deleting it sees them too.
        let collected = svc.store().collect_subtree_ids(&node).await.unwrap();
        for id in thread.iter().chain([&node, &child]) {
            assert!(collected.contains(id), "{id} not collected");
        }
        assert!(!collected.contains(&survives));

        let result = svc
            .delete_node(&node, version(&svc, &node).await)
            .await
            .unwrap();
        assert_eq!(result.deleted_count, 5);
        for id in thread.iter().chain([&node, &child]) {
            assert!(!exists(&svc, id).await, "{id} outlived its node");
        }
        assert!(exists(&svc, &survives).await);
        assert_eq!(all_comments(&svc).await.len(), 1);
    }

    #[tokio::test]
    async fn every_single_node_delete_takes_its_comments_and_leaves_its_children() {
        let (svc, _tmp) = service().await;
        // delete_leaf_node
        let leaf = text(&svc, "leaf", None).await;
        let on_leaf = svc.create_comment(&leaf, "c", None).await.unwrap();
        let on_leaf_reply = svc.reply_to_comment(&on_leaf, "r").await.unwrap();
        svc.delete_leaf_node(&leaf, version(&svc, &leaf).await)
            .await
            .unwrap();
        assert!(!exists(&svc, &on_leaf).await && !exists(&svc, &on_leaf_reply).await);

        // delete_with_version_check
        let checked = text(&svc, "checked", None).await;
        let child = text(&svc, "child", Some(&checked)).await;
        let on_checked = svc.create_comment(&checked, "c", None).await.unwrap();
        assert_eq!(
            svc.delete_with_version_check(&checked, version(&svc, &checked).await)
                .await
                .unwrap(),
            1
        );
        assert!(!exists(&svc, &on_checked).await);
        assert!(exists(&svc, &child).await, "a single delete took a child");

        // delete_node_unchecked
        let unchecked = text(&svc, "unchecked", None).await;
        let on_unchecked = svc.create_comment(&unchecked, "c", None).await.unwrap();
        svc.delete_node_unchecked(&unchecked).await.unwrap();
        assert!(!exists(&svc, &on_unchecked).await);

        // bulk_delete
        let first = text(&svc, "first", None).await;
        let second = text(&svc, "second", None).await;
        let on_first = svc.create_comment(&first, "c", None).await.unwrap();
        let on_second = svc.create_comment(&second, "c", None).await.unwrap();
        let on_second_reply = svc.reply_to_comment(&on_second, "r").await.unwrap();
        svc.bulk_delete(vec![first.clone(), second.clone()])
            .await
            .unwrap();
        for id in [&on_first, &on_second, &on_second_reply] {
            assert!(!exists(&svc, id).await, "{id} outlived its node");
        }

        assert!(all_comments(&svc).await.is_empty());
    }

    #[tokio::test]
    async fn merging_a_node_moves_its_comments_with_their_ranges_and_replies() {
        let (svc, _tmp) = service().await;
        let survivor = text(&svc, "survivor", None).await;
        let merged = text(&svc, "merged text", None).await;
        let on_survivor = svc
            .create_comment(&survivor, "already here", None)
            .await
            .unwrap();
        let ranged = svc
            .create_comment(&merged, "ranged", Some(range(0, 6, "merged")))
            .await
            .unwrap();
        let reply = svc.reply_to_comment(&ranged, "reply").await.unwrap();
        let whole = svc.create_comment(&merged, "whole", None).await.unwrap();

        svc.delete_merged_node(&merged, version(&svc, &merged).await, &survivor)
            .await
            .unwrap();

        assert!(!exists(&svc, &merged).await);
        let threads = svc.get_comments(&survivor).await.unwrap();
        let mut ids = comment_ids(&threads);
        ids.sort();
        let mut expected = vec![on_survivor, ranged.clone(), whole.clone()];
        expected.sort();
        assert_eq!(ids, expected);
        let moved = threads.iter().find(|t| t.comment.id == ranged).unwrap();
        assert_eq!(moved.range, Some(range(0, 6, "merged")));
        assert_eq!(
            moved
                .replies
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec![reply.as_str()]
        );
        let whole_thread = threads.iter().find(|t| t.comment.id == whole).unwrap();
        assert_eq!(whole_thread.range, None);
    }

    #[tokio::test]
    async fn a_merge_deletes_the_comments_on_the_merged_nodes_descendants() {
        let (svc, _tmp) = service().await;
        let survivor = text(&svc, "survivor", None).await;
        let (node, child, thread) = commented_subtree(&svc).await;

        svc.delete_merged_node(&node, version(&svc, &node).await, &survivor)
            .await
            .unwrap();

        let moved = comment_ids(&svc.get_comments(&survivor).await.unwrap());
        assert_eq!(moved, vec![thread[0].clone()]);
        assert!(
            exists(&svc, &thread[1]).await,
            "the moved comment lost its reply"
        );
        assert!(!exists(&svc, &child).await);
        assert!(
            !exists(&svc, &thread[2]).await,
            "a descendant's comment survived"
        );
    }

    #[tokio::test]
    async fn a_merge_into_a_node_that_takes_no_comments_or_into_its_own_subtree_is_refused() {
        let (svc, _tmp) = service().await;
        let (node, child, thread) = commented_subtree(&svc).await;
        let comment = &thread[0];

        for survivor in [
            child.as_str(),
            comment.as_str(),
            node.as_str(),
            "no-such-node",
        ] {
            assert!(
                svc.delete_merged_node(&node, version(&svc, &node).await, survivor)
                    .await
                    .is_err(),
                "a merge into {survivor} was accepted"
            );
        }
        assert!(exists(&svc, &node).await);
        assert_eq!(svc.get_comments(&node).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn merging_duplicates_moves_the_losers_comments_with_their_ranges() {
        let (svc, _tmp) = service().await;
        let survivor = text(&svc, "same", None).await;
        let loser = text(&svc, "same", None).await;
        let comment = svc
            .create_comment(&loser, "on the loser", Some(range(0, 4, "same")))
            .await
            .unwrap();

        svc.merge_nodes(&survivor, &loser, None).await.unwrap();

        let threads = svc.get_comments(&survivor).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![comment]);
        assert_eq!(threads[0].range, Some(range(0, 4, "same")));
        assert!(svc.get_comments(&loser).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn splitting_a_node_leaves_its_comments_on_the_original() {
        let (svc, _tmp) = service().await;
        let original = text(&svc, "first half second half", None).await;
        let comment = svc
            .create_comment(
                &original,
                "on the second half",
                Some(range(11, 22, "second half")),
            )
            .await
            .unwrap();

        // The editor's split: the original keeps the first half and a new
        // node after it takes the rest.
        svc.update_node(
            &original,
            version(&svc, &original).await,
            NodeUpdate {
                content: Some("first half".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let split = text(&svc, " second half", None).await;

        let threads = svc.get_comments(&original).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![comment]);
        assert_eq!(threads[0].range, Some(range(11, 22, "second half")));
        assert!(svc.get_comments(&split).await.unwrap().is_empty());
    }

    async fn chat(svc: &NodeService) -> String {
        svc.create_node(Node::new(
            "ai-chat-native".to_string(),
            "A chat".to_string(),
            json!({ "agent": "nodespace" }),
        ))
        .await
        .unwrap()
    }

    /// `result` is a refusal of the write, naming the rule by `fragment`.
    fn assert_refused(result: Result<(), NodeServiceError>, fragment: &str) {
        match result {
            Err(NodeServiceError::InvalidUpdate(message)) => assert!(
                message.contains(fragment),
                "refused for another reason: {message}"
            ),
            other => panic!("expected a refusal naming '{fragment}', got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_duplicate_merge_never_moves_a_comment_or_its_replies_to_another_node() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let other = text(&svc, "other", None).await;
        let comment = svc
            .create_comment(&target, "on target", None)
            .await
            .unwrap();
        let reply = svc.reply_to_comment(&comment, "reply").await.unwrap();
        let second = svc.create_comment(&target, "second", None).await.unwrap();

        // A comment or a reply on either side: the merge would hand its
        // comment_on, or its replies, to the other node.
        for (survivor, loser) in [
            (&other, &comment),
            (&comment, &other),
            (&other, &reply),
            (&second, &comment),
        ] {
            assert_refused(
                svc.merge_nodes(survivor, loser, None).await.map(|_| ()),
                "is never merged",
            );
            assert_refused(
                svc.preview_merge(survivor, loser).await.map(|_| ()),
                "is never merged",
            );
        }

        // Comments that would land on a node that takes none.
        let chat = chat(&svc).await;
        assert_refused(
            svc.merge_nodes(&chat, &target, None).await.map(|_| ()),
            "which takes none",
        );
        assert_refused(
            svc.preview_merge(&chat, &target).await.map(|_| ()),
            "which takes none",
        );

        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![comment.clone(), second]);
        assert_eq!(threads[0].replies.len(), 1);
        assert!(svc.get_comments(&other).await.unwrap().is_empty());
        assert!(svc.get_comments(&chat).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_comment_on_edge_from_a_node_that_is_not_a_comment_is_never_followed() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let stray = text(&svc, "not a comment", None).await;
        let under_stray = text(&svc, "under it", Some(&stray)).await;
        let now = chrono::Utc::now().to_rfc3339();
        svc.store()
            .write()
            .await
            .execute(
                "INSERT INTO relationship \
                 (in_node, out_node, relationship_type, created_at, modified_at) \
                 VALUES (?1, ?2, ?3, ?4, ?4)",
                libsql::params![
                    stray.clone(),
                    target.clone(),
                    crate::models::COMMENT_ON,
                    now
                ],
            )
            .await
            .unwrap();

        assert!(svc.get_comments(&target).await.unwrap().is_empty());
        let deleted = svc.store().collect_subtree_ids(&target).await.unwrap();
        assert_eq!(deleted, vec![target.clone()]);

        svc.delete_node(&target, version(&svc, &target).await)
            .await
            .unwrap();
        assert!(exists(&svc, &stray).await);
        assert!(exists(&svc, &under_stray).await);
    }

    /// The version of the `comment_on` edge from `comment`.
    async fn comment_on_version(svc: &NodeService, comment: &str) -> i64 {
        let conn = svc.store().read().await.unwrap();
        let mut rows = conn
            .query(
                "SELECT version FROM relationship WHERE in_node = ?1 AND relationship_type = ?2",
                libsql::params![comment.to_string(), crate::models::COMMENT_ON],
            )
            .await
            .unwrap();
        rows.next().await.unwrap().unwrap().get(0).unwrap()
    }

    #[tokio::test]
    async fn a_merge_moves_a_comment_on_edge_as_a_new_version_of_it() {
        let (svc, _tmp) = service().await;
        let survivor = text(&svc, "survivor", None).await;
        let merged = text(&svc, "merged", None).await;
        let comment = svc.create_comment(&merged, "moves", None).await.unwrap();
        let before = comment_on_version(&svc, &comment).await;

        svc.delete_merged_node(&merged, version(&svc, &merged).await, &survivor)
            .await
            .unwrap();

        assert_eq!(comment_on_version(&svc, &comment).await, before + 1);
    }

    /// Backlinks are exempt from the rule that keeps comments out of
    /// relationship panels: a comment or a reply that links to a node is one
    /// of the places that node is mentioned.
    #[tokio::test]
    async fn a_comment_and_a_reply_that_link_to_a_node_are_in_its_backlinks() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let linked = text(&svc, "linked", None).await;
        let link = format!("see [linked](nodespace://{linked})");
        let comment = svc.create_comment(&target, &link, None).await.unwrap();
        let reply = svc.reply_to_comment(&comment, &link).await.unwrap();

        let mut backlinks = svc.get_mentioned_by(&linked).await.unwrap();
        backlinks.sort();
        let mut expected = vec![comment.clone(), reply];
        expected.sort();
        assert_eq!(backlinks, expected);

        // An edit that drops the link takes the comment out of them.
        svc.edit_comment(&comment, version(&svc, &comment).await, "no link")
            .await
            .unwrap();
        assert!(!svc
            .get_mentioned_by(&linked)
            .await
            .unwrap()
            .contains(&comment));
    }

    #[tokio::test]
    async fn a_comment_on_a_date_page_creates_the_page() {
        let (svc, _tmp) = service().await;
        let date = "2026-12-06";
        let comment = svc.create_comment(date, "on the day", None).await.unwrap();
        assert!(exists(&svc, date).await);
        assert_eq!(
            comment_ids(&svc.get_comments(date).await.unwrap()),
            vec![comment]
        );
    }

    async fn of_type(svc: &NodeService, node_type: &str, content: &str) -> String {
        svc.create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: node_type.to_string(),
            content: content.to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap()
    }

    async fn set_content(svc: &NodeService, id: &str, content: &str) {
        svc.update_node(
            id,
            version(svc, id).await,
            NodeUpdate {
                content: Some(content.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    fn refusal(result: Result<String, NodeServiceError>) -> String {
        result.expect_err("refused").to_string()
    }

    #[tokio::test]
    async fn a_comment_by_quote_stores_the_displayed_texts_range_and_quote() {
        let (svc, _tmp) = service().await;
        let target = text(
            &svc,
            "Ship the **new [importer](https://x.io)** by `friday`",
            None,
        )
        .await;
        let comment = svc
            .create_comment_by_quote(&target, "which one?", "new importer")
            .await
            .unwrap();
        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![comment]);
        // The same range a selection of that text in the app stores.
        assert_eq!(threads[0].range, Some(range(9, 21, "new importer")));
        assert_eq!(threads[0].highlight, Some(range(9, 21, "new importer")));
        assert!(!threads[0].highlight_lost);
    }

    #[tokio::test]
    async fn a_quote_that_is_absent_or_repeated_is_refused_saying_which() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "the cat and the **dog**", None).await;

        let absent = refusal(svc.create_comment_by_quote(&target, "x", "**dog**").await);
        assert!(absent.contains("does not occur"), "{absent}");
        let repeated = refusal(svc.create_comment_by_quote(&target, "x", "the").await);
        assert!(repeated.contains("occurs 2 times"), "{repeated}");
        let empty = refusal(svc.create_comment_by_quote(&target, "x", "").await);
        assert!(empty.contains("empty"), "{empty}");
        assert!(svc.get_comments(&target).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_range_that_does_not_show_its_quote_is_refused() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "the **quick** fox", None).await;
        let wrong = refusal(
            svc.create_comment(&target, "x", Some(range(0, 3, "quick")))
                .await,
        );
        assert!(wrong.contains("it shows \"the\""), "{wrong}");
        let outside = refusal(
            svc.create_comment(&target, "x", Some(range(10, 40, "fox")))
                .await,
        );
        assert!(outside.contains("not a range"), "{outside}");
        // The markdown source's positions are not the displayed text's.
        assert!(svc
            .create_comment(&target, "x", Some(range(6, 11, "quick")))
            .await
            .is_err());
        svc.create_comment(&target, "x", Some(range(4, 9, "quick")))
            .await
            .unwrap();
    }

    /// A selection that starts or ends inside formatting is widened to the
    /// whole unit, and is stored as the start, end and quote a comment by
    /// quote on the same text stores.
    #[tokio::test]
    async fn a_selection_is_widened_and_stored_as_a_comment_by_its_quote_is() {
        let (svc, _tmp) = service().await;
        let mention = text(&svc, "IT help desk", None).await;
        let content =
            format!("meet [IT](nodespace://{mention}) for accounts and **two-factor** setup");
        let by_selection = text(&svc, &content, None).await;
        let by_quote = text(&svc, &content, None).await;
        // "meet \u{FFFC} for accounts and two-factor setup": "two" ends inside the bold.
        svc.create_comment(
            &by_selection,
            "x",
            Some(range(5, 27, "\u{FFFC} for accounts and two")),
        )
        .await
        .unwrap();
        let widened = "\u{FFFC} for accounts and two-factor";
        svc.create_comment_by_quote(&by_quote, "x", widened)
            .await
            .unwrap();
        let stored = |threads: Vec<CommentThread>| threads[0].range.clone().unwrap();
        let selected = stored(svc.get_comments(&by_selection).await.unwrap());
        assert_eq!(selected, range(5, 34, widened));
        assert_eq!(selected, stored(svc.get_comments(&by_quote).await.unwrap()));
    }

    #[tokio::test]
    async fn a_type_not_shown_as_inline_markdown_takes_whole_node_comments_only() {
        let (svc, _tmp) = service().await;
        let code = of_type(&svc, "code-block", "```\nlet a = 1;\n```").await;
        let by_quote = refusal(svc.create_comment_by_quote(&code, "x", "let").await);
        assert!(
            by_quote.contains("not shown as inline markdown"),
            "{by_quote}"
        );
        let by_range = refusal(
            svc.create_comment(&code, "x", Some(range(0, 3, "```")))
                .await,
        );
        assert!(
            by_range.contains("not shown as inline markdown"),
            "{by_range}"
        );
        svc.create_comment(&code, "whole node", None).await.unwrap();

        let header = of_type(&svc, "header", "## The **plan**").await;
        let on_header = svc
            .create_comment_by_quote(&header, "x", "The plan")
            .await
            .unwrap();
        assert_eq!(
            svc.get_comments(&header).await.unwrap()[0].range,
            Some(range(0, 8, "The plan")),
            "a header's displayed text has no # marks: {on_header}"
        );
    }

    #[tokio::test]
    async fn a_highlight_stays_moves_or_is_lost_as_the_text_changes() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "the quick fox", None).await;
        let comment = svc
            .create_comment_by_quote(&target, "x", "quick")
            .await
            .unwrap();

        // Formatting around the range keeps it where it is.
        set_content(&svc, &target, "the **quick** fox").await;
        let thread = svc.get_comments(&target).await.unwrap().remove(0);
        assert_eq!(thread.highlight, Some(range(4, 9, "quick")));

        // Text before it moves it to the quote's only occurrence.
        set_content(&svc, &target, "so, the very quick fox").await;
        let thread = svc.get_comments(&target).await.unwrap().remove(0);
        assert_eq!(thread.highlight, Some(range(13, 18, "quick")));
        assert_eq!(thread.range, Some(range(4, 9, "quick")), "the stored range");

        // Gone, or repeated away from the range: lost.
        set_content(&svc, &target, "the slow fox").await;
        let thread = svc.get_comments(&target).await.unwrap().remove(0);
        assert!(thread.highlight_lost);
        set_content(&svc, &target, "a quick, quick fox").await;
        assert!(svc.get_comments(&target).await.unwrap()[0].highlight_lost);
        assert_eq!(
            svc.count_comments(&target).await.unwrap().lost_highlights,
            1
        );
        let highlights = svc.get_highlights(&target).await.unwrap();
        assert_eq!(
            highlights.displayed_text.as_deref(),
            Some("a quick, quick fox")
        );
        assert_eq!(
            highlights.highlights,
            vec![CommentHighlight {
                comment_id: comment,
                range: range(4, 9, "quick"),
                highlight: None,
            }]
        );

        // A whole-node comment is never lost.
        svc.create_comment(&target, "whole", None).await.unwrap();
        assert_eq!(
            svc.count_comments(&target).await.unwrap().lost_highlights,
            1
        );
    }

    #[tokio::test]
    async fn renaming_a_mentioned_node_does_not_move_a_highlight() {
        let (svc, _tmp) = service().await;
        let person = text(&svc, "Al", None).await;
        let target = text(
            &svc,
            &format!("ask [Al](nodespace://{person}) about the plan"),
            None,
        )
        .await;
        svc.create_comment_by_quote(&target, "x", "the plan")
            .await
            .unwrap();
        let before = svc.get_comments(&target).await.unwrap().remove(0);

        set_content(&svc, &person, "Alexandra Smith").await;
        set_content(
            &svc,
            &target,
            &format!("ask [Alexandra Smith](nodespace://{person}) about the plan"),
        )
        .await;
        let after = svc.get_comments(&target).await.unwrap().remove(0);
        assert_eq!(after.highlight, before.range);
        assert_eq!(after.highlight, Some(range(12, 20, "the plan")));
    }

    #[tokio::test]
    async fn resolving_highlights_writes_nothing() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "the quick fox", None).await;
        let comment = svc
            .create_comment_by_quote(&target, "x", "quick")
            .await
            .unwrap();
        // The highlight now moves, which a write-back would store.
        set_content(&svc, &target, "so, the quick fox").await;
        let target_before = svc.get_node(&target).await.unwrap().unwrap();
        let comment_before = svc.get_node(&comment).await.unwrap().unwrap();
        let edge_before = svc.store().get_comments_on(&target).await.unwrap();

        svc.get_comments(&target).await.unwrap();
        svc.get_root_comments(&target).await.unwrap();
        svc.get_highlights(&target).await.unwrap();
        svc.count_comments(&target).await.unwrap();

        assert_eq!(svc.get_node(&target).await.unwrap().unwrap(), target_before);
        assert_eq!(
            svc.get_node(&comment).await.unwrap().unwrap(),
            comment_before
        );
        assert_eq!(
            svc.store().get_comments_on(&target).await.unwrap(),
            edge_before
        );
        assert_eq!(
            edge_before[0].1,
            json!({"start": 4, "end": 9, "quote": "quick"}),
            "the stored range is the one the comment was made with"
        );
    }

    /// A comment as another copy of the database made it: its own id, text
    /// and version.
    fn replicated(content: &str) -> Node {
        let mut comment = Node::new("comment".to_string(), content.to_string(), json!({}));
        comment.version = 3;
        comment.created_at = written(1);
        comment.modified_at = written(2);
        comment
    }

    /// A fixed time on another device, `day` days into 2026.
    fn written(day: u32) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        chrono::Utc
            .with_ymd_and_hms(2026, 1, day, 9, 30, 0)
            .unwrap()
    }

    /// The local person as both authors.
    async fn authors(svc: &NodeService) -> ReplicatedAuthors {
        let person = svc.get_local_person().await.unwrap().unwrap().id;
        ReplicatedAuthors {
            created_by: person.clone(),
            modified_by: person,
        }
    }

    /// A new person node.
    async fn person(svc: &NodeService) -> String {
        svc.create_node(Node::new("person".to_string(), String::new(), json!({})))
            .await
            .unwrap()
    }

    /// The ids `node_id` reaches by `relationship`.
    async fn related(svc: &NodeService, node_id: &str, relationship: &str) -> Vec<String> {
        svc.get_related_nodes(node_id, relationship, "out")
            .await
            .unwrap()
            .into_iter()
            .map(|node| node.id)
            .collect()
    }

    #[tokio::test]
    async fn a_replicated_comment_is_created_with_its_link_as_it_was_made() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "The quick brown fox", None).await;
        let comment = replicated("made elsewhere");
        let id = svc
            .create_replicated_comment(comment.clone(), &target, json!({}), authors(&svc).await)
            .await
            .unwrap();
        assert_eq!(id, comment.id);
        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![comment.id.clone()]);
        assert_eq!(threads[0].range, None);
        let stored = svc.get_node(&comment.id).await.unwrap().unwrap();
        assert_eq!(stored.content, "made elsewhere");
        assert_eq!(stored.version, 3, "the version it was made with is kept");
        // A reply to it is made through the ordinary reply.
        let reply = svc.reply_to_comment(&id, "a reply").await.unwrap();
        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(threads[0].replies[0].id, reply);
    }

    #[tokio::test]
    async fn a_replicated_range_comment_keeps_the_range_it_was_drawn_with() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "The quick brown fox", None).await;
        let range = json!({"start": 4, "end": 9, "quote": "quick"});
        let id = svc
            .create_replicated_comment(
                replicated("on quick"),
                &target,
                range.clone(),
                authors(&svc).await,
            )
            .await
            .unwrap();
        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(
            threads[0].range,
            Some(CommentRange {
                start: 4,
                end: 9,
                quote: "quick".to_string()
            })
        );
        assert!(!threads[0].highlight_lost);
        // Stored as drawn on the other copy, even where this copy's text
        // differs: the highlight is lost, as after an edit.
        let elsewhere = svc
            .create_replicated_comment(
                replicated("on slow"),
                &target,
                json!({"start": 0, "end": 4, "quote": "slow"}),
                authors(&svc).await,
            )
            .await
            .unwrap();
        let threads = svc.get_comments(&target).await.unwrap();
        let lost = threads.iter().find(|t| t.comment.id == elsewhere).unwrap();
        assert!(lost.highlight_lost);
        assert_eq!(svc.get_comment_target(&id).await.unwrap().target_id, target);
    }

    #[tokio::test]
    async fn a_replicated_comment_is_refused_where_a_comment_would_be() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "The quick brown fox", None).await;
        let comment = svc.create_comment(&target, "comment", None).await.unwrap();
        let reply = svc.reply_to_comment(&comment, "reply").await.unwrap();
        let before = all_comments(&svc).await;

        // A missing target, a comment and a reply as the target.
        for refused in ["no-such-node", comment.as_str(), reply.as_str()] {
            assert!(
                svc.create_replicated_comment(
                    replicated("x"),
                    refused,
                    json!({}),
                    authors(&svc).await
                )
                .await
                .is_err(),
                "a replicated comment on {refused} was accepted"
            );
        }
        // A missing target is reported as a missing node.
        let missing = svc
            .create_replicated_comment(
                replicated("x"),
                "no-such-node",
                json!({}),
                authors(&svc).await,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(missing, NodeServiceError::NodeNotFound { .. }),
            "{missing:?}"
        );
        // A link that is not a range, a range backwards, a field comment_on
        // does not declare.
        for link in [
            json!({"start": 4}),
            json!({"start": 9, "end": 4, "quote": "quick"}),
            json!({"start": 4, "end": 9, "quote": "quick", "colour": "red"}),
        ] {
            assert!(
                svc.create_replicated_comment(
                    replicated("x"),
                    &target,
                    link.clone(),
                    authors(&svc).await
                )
                .await
                .is_err(),
                "a replicated comment with the link {link} was accepted"
            );
        }
        // A node that is not a comment, and a comment that exists already.
        // Both are refused as what they are, before anything is written: a
        // replicating writer reads an invalid update as an answer about the
        // row, not as a store failure to try again.
        let not_a_comment = Node::new("text".to_string(), "x".to_string(), json!({}));
        let refused = svc
            .create_replicated_comment(not_a_comment, &target, json!({}), authors(&svc).await)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, NodeServiceError::InvalidUpdate(m) if m.contains("not a comment")),
            "{refused:?}"
        );
        let existing = svc.get_node(&comment).await.unwrap().unwrap();
        let refused = svc
            .create_replicated_comment(existing, &target, json!({}), authors(&svc).await)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, NodeServiceError::InvalidUpdate(m) if m.contains("exists already")),
            "{refused:?}"
        );
        assert_eq!(all_comments(&svc).await, before, "nothing was left behind");
        // The ordinary create still refuses a comment without its link.
        assert!(svc.create_node(replicated("orphan")).await.is_err());
    }

    #[tokio::test]
    async fn a_replicated_comment_follows_its_node_when_the_node_is_deleted() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "target", None).await;
        let id = svc
            .create_replicated_comment(
                replicated("made elsewhere"),
                &target,
                json!({}),
                authors(&svc).await,
            )
            .await
            .unwrap();
        svc.delete_node(&target, version(&svc, &target).await)
            .await
            .unwrap();
        assert!(svc.get_node(&id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_replicated_comment_keeps_its_authors_and_the_times_it_was_written() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "commented on", None).await;
        let (ada, grace) = (person(&svc).await, person(&svc).await);
        let by = ReplicatedAuthors {
            created_by: ada.clone(),
            modified_by: grace.clone(),
        };
        // Written before a comment made here, it comes first.
        let local = svc
            .create_comment(&target, "made here", None)
            .await
            .unwrap();
        let id = svc
            .create_replicated_comment(replicated("made elsewhere"), &target, json!({}), by)
            .await
            .unwrap();
        let stored = svc.get_node(&id).await.unwrap().unwrap();
        assert_eq!(stored.created_at, written(1));
        assert_eq!(stored.modified_at, written(2));
        assert_eq!(related(&svc, &id, "created_by").await, vec![ada.clone()]);
        assert_eq!(related(&svc, &id, "modified_by").await, vec![grace]);
        let threads = svc.get_comments(&target).await.unwrap();
        assert_eq!(comment_ids(&threads), vec![id.clone(), local]);
        assert_eq!(threads[0].authors[&id].id, ada);
    }

    #[tokio::test]
    async fn a_replicated_comment_waits_for_an_author_this_copy_lacks_and_refuses_one_that_is_not_a_person(
    ) {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "commented on", None).await;
        let before = all_comments(&svc).await;
        let ada = person(&svc).await;
        let missing = svc
            .create_replicated_comment(
                replicated("x"),
                &target,
                json!({}),
                ReplicatedAuthors {
                    created_by: ada.clone(),
                    modified_by: "not-here-yet".to_string(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(missing, NodeServiceError::NodeNotFound { .. }),
            "{missing:?}"
        );
        let refused = svc
            .create_replicated_comment(
                replicated("x"),
                &target,
                json!({}),
                ReplicatedAuthors {
                    created_by: target.clone(),
                    modified_by: ada,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, NodeServiceError::InvalidUpdate(m) if m.contains("not a person")),
            "{refused:?}"
        );
        assert_eq!(all_comments(&svc).await, before, "nothing was left behind");
    }

    #[tokio::test]
    async fn a_replicated_reply_is_a_comment_replying_to_its_comment_with_its_authors_and_times() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "commented on", None).await;
        let comment = svc
            .create_replicated_comment(replicated("c"), &target, json!({}), authors(&svc).await)
            .await
            .unwrap();
        let earlier = svc.reply_to_comment(&comment, "made here").await.unwrap();
        let ada = person(&svc).await;
        let mut reply = Node::new(
            "comment".to_string(),
            "from elsewhere".to_string(),
            json!({}),
        );
        reply.created_at = written(3);
        reply.modified_at = written(4);
        reply.version = 5;
        let by = ReplicatedAuthors {
            created_by: ada.clone(),
            modified_by: ada.clone(),
        };
        let id = svc
            .create_replicated_reply(reply.clone(), &comment, by.clone())
            .await
            .unwrap();
        assert_eq!(id, reply.id);
        let stored = svc.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            (stored.created_at, stored.modified_at, stored.version),
            (written(3), written(4), 5),
            "it keeps the times and the version it was sent with"
        );
        assert_eq!(related(&svc, &id, "created_by").await, vec![ada.clone()]);
        assert_eq!(related(&svc, &id, "modified_by").await, vec![ada]);
        assert_eq!(
            related(&svc, &id, crate::models::REPLY_TO).await,
            vec![comment.clone()]
        );
        assert!(svc.get_parent(&id).await.unwrap().is_none());
        let threads = svc.get_comments(&target).await.unwrap();
        let replies: Vec<_> = threads[0].replies.iter().map(|r| r.id.clone()).collect();
        assert_eq!(
            replies,
            vec![id.clone(), earlier.clone()],
            "replies order by when they were written, so one written on another copy in \
             January comes before one made here today"
        );

        // Created once; a missing comment or author is reported as missing;
        // a node that is not a comment, or a reply to a reply, is refused.
        let again = svc
            .create_replicated_reply(reply, &comment, by.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(&again, NodeServiceError::InvalidUpdate(m) if m.contains("exists already")),
            "{again:?}"
        );
        // A reply that arrives before its comment waits for it.
        let orphan = Node::new("comment".to_string(), "x".to_string(), json!({}));
        let early = svc
            .create_replicated_reply(orphan.clone(), "no-such-comment", by.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(early, NodeServiceError::NodeNotFound { .. }),
            "{early:?}"
        );
        let unknown = svc
            .create_replicated_reply(
                orphan.clone(),
                &comment,
                ReplicatedAuthors {
                    created_by: "not-here-yet".to_string(),
                    modified_by: by.modified_by.clone(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(unknown, NodeServiceError::NodeNotFound { .. }),
            "{unknown:?}"
        );
        assert!(
            svc.get_node(&orphan.id).await.unwrap().is_none(),
            "nothing was left behind"
        );
        let not_a_comment = Node::new("text".to_string(), "x".to_string(), json!({}));
        let refused = svc
            .create_replicated_reply(not_a_comment, &comment, by.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, NodeServiceError::InvalidUpdate(m) if m.contains("not a comment")),
            "{refused:?}"
        );
        let nested = svc
            .create_replicated_reply(orphan.clone(), &earlier, by)
            .await
            .unwrap_err();
        assert!(
            matches!(&nested, NodeServiceError::InvalidUpdate(m) if m.contains("is a reply")),
            "{nested:?}"
        );
        assert!(svc.get_node(&orphan.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_edit_from_another_copy_records_its_modifier_and_time_and_nothing_else() {
        let (svc, _tmp) = service().await;
        let target = text(&svc, "commented on", None).await;
        let ada = person(&svc).await;
        let grace = person(&svc).await;
        let id = svc
            .create_replicated_comment(
                replicated("c"),
                &target,
                json!({}),
                ReplicatedAuthors {
                    created_by: ada.clone(),
                    modified_by: ada.clone(),
                },
            )
            .await
            .unwrap();
        let version = version(&svc, &id).await;
        svc.record_replicated_origin(
            &id,
            ReplicatedAuthors {
                created_by: ada.clone(),
                modified_by: grace.clone(),
            },
            written(1),
            written(5),
        )
        .await
        .unwrap();
        let stored = svc.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            (stored.created_at, stored.modified_at),
            (written(1), written(5))
        );
        assert_eq!(stored.version, version, "no version changes");
        assert_eq!(related(&svc, &id, "created_by").await, vec![ada]);
        assert_eq!(related(&svc, &id, "modified_by").await, vec![grace.clone()]);
        // The other copy's creator replaces one this copy recorded.
        svc.record_replicated_origin(
            &id,
            ReplicatedAuthors {
                created_by: grace.clone(),
                modified_by: grace.clone(),
            },
            written(1),
            written(5),
        )
        .await
        .unwrap();
        assert_eq!(related(&svc, &id, "created_by").await, vec![grace.clone()]);
        let missing = svc
            .record_replicated_origin(
                "no-such-node",
                ReplicatedAuthors {
                    created_by: grace.clone(),
                    modified_by: grace,
                },
                written(1),
                written(5),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(missing, NodeServiceError::NodeNotFound { .. }),
            "{missing:?}"
        );
    }

    /// Where the database names a signed-in author for every write, a
    /// replicated comment, reply and edit still keep the authors they were
    /// sent with, whatever write context the caller uses.
    #[tokio::test]
    async fn a_replicated_write_keeps_its_authors_where_the_database_names_a_signed_in_author() {
        let tmp = TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let plain = NodeService::new(&mut store).await.unwrap();
        let me = plain.get_local_person().await.unwrap().unwrap().id;
        let (ada, grace) = (person(&plain).await, person(&plain).await);
        let target = text(&plain, "commented on", None).await;
        drop(plain);
        let svc = NodeService::new_with_extensions(
            &mut store,
            &crate::extensions::DataExtensions::none().write_author(Arc::new(Always(me.clone()))),
        )
        .await
        .unwrap();
        let by = |created_by: &str, modified_by: &str| ReplicatedAuthors {
            created_by: created_by.to_string(),
            modified_by: modified_by.to_string(),
        };

        let comment = svc
            .create_replicated_comment(replicated("c"), &target, json!({}), by(&ada, &ada))
            .await
            .unwrap();
        assert_eq!(
            related(&svc, &comment, "created_by").await,
            vec![ada.clone()]
        );
        assert_eq!(
            related(&svc, &comment, "modified_by").await,
            vec![ada.clone()]
        );

        let reply = Node::new("comment".to_string(), "r".to_string(), json!({}));
        let reply = svc
            .create_replicated_reply(reply, &comment, by(&grace, &ada))
            .await
            .unwrap();
        assert_eq!(
            related(&svc, &reply, "created_by").await,
            vec![grace.clone()]
        );
        assert_eq!(
            related(&svc, &reply, "modified_by").await,
            vec![ada.clone()]
        );

        svc.record_replicated_origin(&comment, by(&ada, &grace), written(1), written(6))
            .await
            .unwrap();
        assert_eq!(related(&svc, &comment, "created_by").await, vec![ada]);
        assert_eq!(related(&svc, &comment, "modified_by").await, vec![grace]);

        // The service keeps its own write context for ordinary writes.
        let mine = svc
            .create_comment(&target, "made here", None)
            .await
            .unwrap();
        assert_eq!(related(&svc, &mine, "created_by").await, vec![me]);
    }

    // Cascade deletes, parent first
    // =========================================================================

    /// A note `ffff…`, a child `eeee…` filed under it, two comments on each
    /// with two replies to each comment, every comment and reply with an id
    /// that sorts before the node it hangs off, so an order taken from the
    /// ids would put it first. Returns each node's id with the id of the
    /// node it hangs off (`None` for the note).
    async fn thread_tree(svc: &Arc<NodeService>) -> Vec<(String, Option<String>)> {
        let note = "ffffffff-0000-4000-8000-000000000000".to_string();
        let child = "eeeeeeee-0000-4000-8000-000000000000".to_string();
        for (id, parent) in [(&note, None), (&child, Some(&note))] {
            svc.create_node_with_parent(CreateNodeParams {
                id: Some(id.clone()),
                node_type: "text".to_string(),
                content: "commented on".to_string(),
                parent_id: parent.cloned(),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        }
        let mut tree = vec![(note.clone(), None), (child.clone(), Some(note.clone()))];
        let by = authors(svc).await;
        for (n, target) in [(0u8, &note), (1, &child)] {
            for c in 0..2u8 {
                let mut comment = replicated("a comment");
                comment.id = format!("{:x}{c}000000-0000-4000-8000-000000000000", n + 2);
                svc.create_replicated_comment(comment.clone(), target, json!({}), by.clone())
                    .await
                    .unwrap();
                tree.push((comment.id.clone(), Some(target.clone())));
                for r in 0..2u8 {
                    let mut reply = replicated("a reply");
                    reply.id = format!("{:x}{c}{r}00000-0000-4000-8000-000000000000", n);
                    svc.create_replicated_reply(reply.clone(), &comment.id, by.clone())
                        .await
                        .unwrap();
                    tree.push((reply.id, Some(comment.id.clone())));
                }
            }
        }
        tree
    }

    /// The ids of the nodes deleted since `events` was subscribed, in the
    /// order their `NodeDeleted` events came.
    fn deleted_in_order(
        events: &mut tokio::sync::broadcast::Receiver<crate::db::events::EventEnvelope>,
    ) -> Vec<String> {
        let mut deleted = Vec::new();
        while let Ok(envelope) = events.try_recv() {
            if let crate::db::events::DomainEvent::NodeDeleted { id, .. } = envelope.event {
                deleted.push(id);
            }
        }
        deleted
    }

    /// Every deleted node whose parent, comment target or comment was
    /// deleted with it comes after it.
    fn assert_parent_first(
        path: &str,
        deleted: &[String],
        tree: &[(String, Option<String>)],
        expected: usize,
    ) {
        assert_eq!(deleted.len(), expected, "{path}: {deleted:?}");
        let at = |id: &str| deleted.iter().position(|d| d == id);
        for (id, parent) in tree {
            if let (Some(child_at), Some(parent_at)) = (at(id), parent.as_deref().and_then(&at)) {
                assert!(
                    parent_at < child_at,
                    "{path}: {id} was deleted before what it hangs off: {deleted:?}"
                );
            }
        }
    }

    /// Every delete that takes other nodes with it announces them parent
    /// first: a note before its children and its comments, a comment before
    /// its replies. A replicating reader that applies the deletes in the
    /// order they come never deletes a comment while its note is still
    /// there, nor a reply before its comment. Each path starts from the
    /// same tree, whose comments and replies all have ids that sort before
    /// what they hang off.
    #[tokio::test]
    async fn a_cascade_delete_announces_each_node_after_what_it_hangs_off() {
        let note = "ffffffff-0000-4000-8000-000000000000";
        let child = "eeeeeeee-0000-4000-8000-000000000000";
        let comment = "20000000-0000-4000-8000-000000000000";
        // The note with its child: 2 notes, 4 comments, 8 replies.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let mut events = svc.subscribe_to_events();
        svc.delete_node(note, version(&svc, note).await)
            .await
            .unwrap();
        assert_parent_first("delete_node", &deleted_in_order(&mut events), &tree, 14);

        // A comment with its replies.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let mut events = svc.subscribe_to_events();
        svc.delete_comment(comment, version(&svc, comment).await)
            .await
            .unwrap();
        assert_parent_first("delete_comment", &deleted_in_order(&mut events), &tree, 3);

        // The note without its child, with a version check.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let mut events = svc.subscribe_to_events();
        svc.delete_with_version_check(note, version(&svc, note).await)
            .await
            .unwrap();
        assert_parent_first(
            "delete_with_version_check",
            &deleted_in_order(&mut events),
            &tree,
            7,
        );

        // The child as a leaf.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let mut events = svc.subscribe_to_events();
        svc.delete_leaf_node(child, version(&svc, child).await)
            .await
            .unwrap();
        assert_parent_first("delete_leaf_node", &deleted_in_order(&mut events), &tree, 7);

        // The note and its child in one batch, the child named first.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let mut events = svc.subscribe_to_events();
        svc.bulk_delete(vec![child.to_string(), note.to_string()])
            .await
            .unwrap();
        assert_parent_first("bulk_delete", &deleted_in_order(&mut events), &tree, 14);

        // The note without its child or a version check.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let mut events = svc.subscribe_to_events();
        svc.delete_node_unchecked(note).await.unwrap();
        assert_parent_first(
            "delete_node_unchecked",
            &deleted_in_order(&mut events),
            &tree,
            7,
        );

        // The note and its child inside a caller's transaction, which
        // announces the nodes in the order the store reports them.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let request = vec![child.to_string(), note.to_string()];
        let deleted = svc
            .store()
            .with_transaction(move |tx| {
                Box::pin(async move { SqliteStore::delete_nodes_in_tx(tx, &request).await })
            })
            .await
            .unwrap();
        let deleted: Vec<String> = deleted.into_iter().map(|(id, _)| id).collect();
        assert_parent_first("delete_nodes_in_tx", &deleted, &tree, 14);

        // A merged block: the child merged into a new block before the note
        // keeps nothing of its own; its comments move, so only it goes.
        // Merging the note itself takes the child, its comments and replies.
        let (svc, _tmp) = service().await;
        let tree = thread_tree(&svc).await;
        let survivor = text(&svc, "survivor", None).await;
        let mut events = svc.subscribe_to_events();
        svc.delete_merged_node(note, version(&svc, note).await, &survivor)
            .await
            .unwrap();
        assert_parent_first(
            "delete_merged_node",
            &deleted_in_order(&mut events),
            &tree,
            8,
        );
    }
}
