//! Comments on a node.
//!
//! A comment is a root node of type `comment` tied to the node it is on by
//! one [`COMMENT_ON`] edge; its replies are `comment-reply` children. Only
//! the comment operations write that edge, so a comment never loses its
//! node and a node never gains a comment through the generic relationship
//! path.

use serde::{Deserialize, Serialize};

/// The relationship from a comment to the node it is on.
pub const COMMENT_ON: &str = "comment_on";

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
