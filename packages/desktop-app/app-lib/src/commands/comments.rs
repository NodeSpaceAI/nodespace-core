//! Comment commands: read a page's comments and a node's highlights, and
//! add, reply to, edit and delete comments; plus the delete that ends the editor's merge
//! of a node into the one before it, which moves the merged node's comments.
//!
//! All commands proxy through the in-process gRPC server (nodespace-daemon).
//! Writes go through the echo-suppressed client, so the window that made a
//! write does not receive it back on its watch stream.

use std::collections::HashMap;

use nodespace_proto::nodespace::{
    CommentRange as CommentRangeProto, CommentResponse, CommentThreadData, CreateCommentRequest,
    DeleteCommentRequest, DeleteMergedNodeRequest, EditCommentRequest, GetCommentTargetRequest,
    GetHighlightsRequest, GetRootCommentsRequest, ReplyToCommentRequest,
};
use tauri::State;
use tonic::Request;

use super::nodes::{proto_node_data_to_node, status_to_command_error, CommandError};
use crate::services::GrpcClient;
use crate::types::{
    CommentRange, CommentTarget, CommentThread, DeleteResult, DeletedComment, Node, NodeHighlights,
    NodeReference, RangeHighlight,
};

/// Every comment on `root_id` and on every node under it, in outline order,
/// each naming the node it is on.
#[tauri::command]
pub async fn get_root_comments(
    client: State<'_, GrpcClient>,
    root_id: String,
) -> Result<Vec<CommentThread>, CommandError> {
    let mut c = client.client().await;
    let resp = c
        .get_root_comments(Request::new(GetRootCommentsRequest { root_id }))
        .await
        .map_err(status_to_command_error)?;
    resp.into_inner()
        .comments
        .into_iter()
        .map(comment_thread_from_proto)
        .collect()
}

/// `node_id`'s displayed text and where each of its range comments is drawn
/// in it now. Nothing is written.
#[tauri::command]
pub async fn get_highlights(
    client: State<'_, GrpcClient>,
    node_id: String,
) -> Result<NodeHighlights, CommandError> {
    let mut c = client.client().await;
    let resp = c
        .get_highlights(Request::new(GetHighlightsRequest { node_id }))
        .await
        .map_err(status_to_command_error)?
        .into_inner();
    let highlights = resp
        .highlights
        .into_iter()
        .map(|h| {
            Ok(RangeHighlight {
                comment_id: h.comment_id,
                range: comment_range_from_proto(h.range.ok_or_else(|| missing("range"))?),
                highlight: h.highlight.map(comment_range_from_proto),
            })
        })
        .collect::<Result<Vec<_>, CommandError>>()?;
    Ok(NodeHighlights {
        displayed_text: resp.displayed_text,
        highlights,
    })
}

/// Add a comment with `content` on `target_id`: on the whole node, or on
/// `selection`, a range of its displayed text as a person selected it, which
/// the daemon widens to whole formatting units.
#[tauri::command]
pub async fn create_comment(
    client: State<'_, GrpcClient>,
    target_id: String,
    content: String,
    selection: Option<CommentRange>,
) -> Result<Node, CommandError> {
    let mut c = client.echo_suppressed_client().await;
    let (quote, start, end) = match selection {
        Some(range) => (Some(range.quote), Some(range.start), Some(range.end)),
        None => (None, None, None),
    };
    let resp = c
        .create_comment(Request::new(CreateCommentRequest {
            target_id,
            content,
            quote,
            start,
            end,
        }))
        .await
        .map_err(status_to_command_error)?;
    comment_node(resp.into_inner())
}

/// Add a reply with `content` to the comment `comment_id`, after its other
/// replies.
#[tauri::command]
pub async fn reply_to_comment(
    client: State<'_, GrpcClient>,
    comment_id: String,
    content: String,
) -> Result<Node, CommandError> {
    let mut c = client.echo_suppressed_client().await;
    let resp = c
        .reply_to_comment(Request::new(ReplyToCommentRequest {
            comment_id,
            content,
        }))
        .await
        .map_err(status_to_command_error)?;
    comment_node(resp.into_inner())
}

/// Replace the text of the comment or reply `id`, at `version` when given,
/// else at its current version.
#[tauri::command]
pub async fn edit_comment(
    client: State<'_, GrpcClient>,
    id: String,
    content: String,
    version: Option<i64>,
) -> Result<Node, CommandError> {
    let mut c = client.echo_suppressed_client().await;
    let resp = c
        .edit_comment(Request::new(EditCommentRequest {
            id,
            content,
            version,
        }))
        .await
        .map_err(status_to_command_error)?;
    comment_node(resp.into_inner())
}

/// Delete the comment `id` with its replies, or the reply `id` alone, at
/// `version` when given, else at its current version.
#[tauri::command]
pub async fn delete_comment(
    client: State<'_, GrpcClient>,
    id: String,
    version: Option<i64>,
) -> Result<DeletedComment, CommandError> {
    let mut c = client.echo_suppressed_client().await;
    let resp = c
        .delete_comment(Request::new(DeleteCommentRequest { id, version }))
        .await
        .map_err(status_to_command_error)?
        .into_inner();
    Ok(DeletedComment {
        id: resp.id,
        deleted_count: resp.deleted_count,
    })
}

/// Delete `node_id`, merged into `survivor_id`, as `delete_node` does, and
/// move the comments on it to `survivor_id` in the same transaction.
#[tauri::command]
pub async fn delete_merged_node(
    client: State<'_, GrpcClient>,
    id: String,
    version: i64,
    survivor_id: String,
) -> Result<DeleteResult, CommandError> {
    let mut c = client.echo_suppressed_client().await;
    let resp = c
        .delete_merged_node(Request::new(DeleteMergedNodeRequest {
            node_id: id,
            version: Some(version),
            survivor_id,
        }))
        .await
        .map_err(status_to_command_error)?
        .into_inner();
    Ok(DeleteResult {
        existed: resp.existed,
        deleted_count: resp.deleted_count,
    })
}

/// Where a link to the comment or reply `id` leads: the comment, or the
/// comment it replies to, and the node that comment is on.
#[tauri::command]
pub async fn get_comment_target(
    client: State<'_, GrpcClient>,
    id: String,
) -> Result<CommentTarget, CommandError> {
    let mut c = client.client().await;
    let resp = c
        .get_comment_target(Request::new(GetCommentTargetRequest { id }))
        .await
        .map_err(status_to_command_error)?
        .into_inner();
    Ok(CommentTarget {
        comment_id: resp.comment_id,
        target_id: resp.target_id,
    })
}

/// The comment or reply a comment write returns.
fn comment_node(resp: CommentResponse) -> Result<Node, CommandError> {
    let node = resp.node.ok_or_else(|| missing("node"))?;
    proto_node_data_to_node(node)
}

fn comment_thread_from_proto(thread: CommentThreadData) -> Result<CommentThread, CommandError> {
    let comment = thread.comment.ok_or_else(|| missing("comment"))?;
    let replies = thread
        .replies
        .into_iter()
        .map(proto_node_data_to_node)
        .collect::<Result<Vec<_>, _>>()?;
    let authors: HashMap<String, NodeReference> = thread
        .authors
        .into_iter()
        .map(|(id, author)| {
            (
                id,
                NodeReference {
                    id: author.id,
                    title: author.title,
                    node_type: author.node_type,
                },
            )
        })
        .collect();
    Ok(CommentThread {
        comment: proto_node_data_to_node(comment)?,
        target_id: thread.target_id,
        range: thread.range.map(comment_range_from_proto),
        highlight: thread.highlight.map(comment_range_from_proto),
        highlight_lost: thread.highlight_lost,
        replies,
        authors,
        locked: thread.locked,
    })
}

fn comment_range_from_proto(range: CommentRangeProto) -> CommentRange {
    CommentRange {
        start: range.start,
        end: range.end,
        quote: range.quote,
    }
}

/// The error for a gRPC response that lacks a field it always carries.
fn missing(field: &str) -> CommandError {
    CommandError {
        message: format!("gRPC response missing {field}"),
        code: "GRPC_ERROR".to_string(),
        details: None,
        conflict_data: None,
        requires_extension: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nodespace_proto::nodespace::{NodeData, NodeReference as NodeReferenceProto};

    fn node_data(id: &str, node_type: &str, content: &str) -> NodeData {
        NodeData {
            id: id.to_string(),
            node_type: node_type.to_string(),
            content: content.to_string(),
            version: 1,
            created_at: "2026-12-06T10:00:00Z".to_string(),
            modified_at: "2026-12-06T10:00:00Z".to_string(),
            properties: "{}".to_string(),
            lifecycle_status: "active".to_string(),
            ..Default::default()
        }
    }

    /// A thread keeps the node it is on, its range and highlight, its
    /// replies in order, its authors and the ids the reader may not change,
    /// and reaches the frontend in camel case.
    #[test]
    fn a_comment_thread_carries_its_target_range_replies_authors_and_locks() {
        let thread = comment_thread_from_proto(CommentThreadData {
            comment: Some(node_data("c1", "comment", "On a word")),
            target_id: "n1".to_string(),
            range: Some(CommentRangeProto {
                start: 4,
                end: 9,
                quote: "quick".to_string(),
            }),
            highlight: None,
            highlight_lost: true,
            replies: vec![
                node_data("r1", "comment", "first"),
                node_data("r2", "comment", "second"),
            ],
            authors: [(
                "c1".to_string(),
                NodeReferenceProto {
                    id: "p1".to_string(),
                    title: Some("Ada".to_string()),
                    node_type: "person".to_string(),
                },
            )]
            .into_iter()
            .collect(),
            locked: vec!["r2".to_string()],
        })
        .unwrap();

        assert_eq!(thread.comment.id, "c1");
        assert_eq!(thread.target_id, "n1");
        assert_eq!(
            thread
                .replies
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r2"]
        );
        let json = serde_json::to_value(&thread).unwrap();
        assert_eq!(json["targetId"], "n1");
        assert_eq!(json["highlightLost"], true);
        assert_eq!(json["highlight"], serde_json::Value::Null);
        assert_eq!(
            json["range"],
            serde_json::json!({"start": 4, "end": 9, "quote": "quick"})
        );
        assert_eq!(json["authors"]["c1"]["title"], "Ada");
        assert_eq!(json["locked"], serde_json::json!(["r2"]));
        assert_eq!(json["comment"]["nodeType"], "comment");
    }

    #[test]
    fn a_thread_without_its_comment_is_an_error() {
        let err = comment_thread_from_proto(CommentThreadData::default()).unwrap_err();
        assert_eq!(err.code, "GRPC_ERROR");
    }
}
