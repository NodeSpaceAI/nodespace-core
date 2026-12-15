//! Comments on a node.
//!
//! A comment is a root node of type `comment` with no children and exactly
//! one of two edges: a [`COMMENT_ON`] edge to the node it is on, or a
//! [`REPLY_TO`] edge to the comment on a node it replies to. Only the comment
//! operations write either edge, so a comment never loses its node or its
//! comment, and a node never gains a comment through the generic relationship
//! path.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{Node, NodeReference};

/// The relationship from a comment to the node it is on.
pub const COMMENT_ON: &str = "comment_on";

/// The relationship from a reply, a comment, to the comment on a node it
/// replies to.
pub const REPLY_TO: &str = "reply_to";

/// The part of a node's text a range comment covers, as its `comment_on`
/// edge stores it. A comment without one is on the whole node.
///
/// `start` and `end` count the node's displayed text in UTF-16 code units,
/// and `quote` is the displayed text they covered when the comment was
/// made, kept so the range can be found again after the text changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CommentRange {
    pub start: u64,
    pub end: u64,
    pub quote: String,
}

/// A comment with its replies, as the app reads a page's comments: the
/// comment, the node it is on, its range and where that is drawn now, who
/// wrote the comment and each reply, and which of them the reader may not
/// change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct CommentThread {
    pub comment: Node,
    /// The node the comment is on.
    pub target_id: String,
    /// The part of the node's text the comment covers; empty for a comment
    /// on the whole node.
    pub range: Option<CommentRange>,
    /// Where the range is drawn in the node's displayed text as it is now;
    /// empty for a comment on the whole node and for a range comment whose
    /// highlight is lost.
    pub highlight: Option<CommentRange>,
    /// A range comment whose quote can no longer be found in the node: shown
    /// among the whole-node comments with its quote.
    pub highlight_lost: bool,
    /// Its replies, the comments that reply to it, oldest first and then
    /// by id.
    pub replies: Vec<Node>,
    /// Who wrote the comment and each reply, keyed by the comment's or the
    /// reply's id. One with no recorded author is absent.
    pub authors: HashMap<String, NodeReference>,
    /// The ids, of the comment and its replies, that the person reading may
    /// not edit or delete, so the app offers neither on them. Empty when the
    /// build reading the database restricts nobody, as core on its own does.
    pub locked: Vec<String>,
}

/// A node's displayed text and where each of its range comments is drawn
/// in it now, as the app reads them to draw highlights on the node and to
/// map a selection to a range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct NodeHighlights {
    /// What a reader sees of the node's content: markdown syntax removed and
    /// a mention as one U+FFFC character. Empty when the node's type is not
    /// shown as inline markdown, which takes whole-node comments only.
    pub displayed_text: Option<String>,
    /// Each range comment on the node, oldest first and then by id.
    pub highlights: Vec<RangeHighlight>,
}

/// One range comment's stored range and where it is drawn now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RangeHighlight {
    pub comment_id: String,
    pub range: CommentRange,
    /// Where it is drawn in the displayed text; empty when it is lost.
    pub highlight: Option<CommentRange>,
}

/// Where a link to a comment leads: the comment it is, or for a reply the
/// comment it replies to, and the node that comment is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct CommentTarget {
    pub comment_id: String,
    pub target_id: String,
}

/// What deleting a comment removed: a comment on a node with its replies,
/// or the one reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DeletedComment {
    pub id: String,
    pub deleted_count: u64,
}
