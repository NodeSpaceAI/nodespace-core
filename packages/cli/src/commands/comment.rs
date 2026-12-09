//! `nodespace comment ...` — add, reply to, edit and delete the comments on a
//! node. A comment is read through the node it is on: `node get --comments`
//! shows them, and `node get` and `node context` show how many there are.

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use nodespace_daemon::nodespace::{
    CommentResponse, CreateCommentRequest, DeleteCommentRequest, EditCommentRequest,
    ReplyToCommentRequest,
};
use serde_json::json;

use crate::commands::skill::sanitize_for_terminal;
use crate::output;
use crate::NodeClient;

#[derive(Subcommand, Debug)]
pub enum CommentAction {
    /// Add a comment on the whole of a node, or with --quote on the part of
    /// its text the quote covers. The node itself is not changed.
    Add(AddArgs),
    /// Reply to a comment. A reply cannot be replied to.
    Reply(ReplyArgs),
    /// Replace the text of a comment or a reply.
    Edit(EditArgs),
    /// Delete a comment with its replies, or one reply.
    Delete(DeleteArgs),
}

#[derive(Args, Debug)]
pub struct AddArgs {
    /// The node the comment is on.
    pub node_id: String,
    /// The comment's text (markdown).
    #[arg(long, value_parser = parse_content)]
    pub content: String,
    /// Comment on this part of the node's text instead of the whole node:
    /// the text as it reads, without markdown, with a mention as the one
    /// character U+FFFC. Refused when it does not occur in the node's
    /// text or occurs more than once, and on a type whose text is not
    /// shown as inline markdown (a code block, a quote block, a table).
    #[arg(long, value_parser = parse_quote)]
    pub quote: Option<String>,
}

#[derive(Args, Debug)]
pub struct ReplyArgs {
    /// The comment replied to.
    pub comment_id: String,
    /// The reply's text (markdown).
    #[arg(long, value_parser = parse_content)]
    pub content: String,
}

#[derive(Args, Debug)]
pub struct EditArgs {
    /// A comment or a reply.
    pub id: String,
    /// The new text (markdown).
    #[arg(long, value_parser = parse_content)]
    pub content: String,
    /// The version the edit applies to; refused when the comment has changed
    /// since. Without it the current version is used.
    #[arg(long)]
    pub version: Option<i64>,
}

#[derive(Args, Debug)]
pub struct DeleteArgs {
    /// A comment or a reply.
    pub id: String,
    /// The version the delete applies to; refused when the comment has
    /// changed since. Without it the current version is used.
    #[arg(long)]
    pub version: Option<i64>,
}

fn parse_content(s: &str) -> Result<String, String> {
    crate::commands::node::refuse_flag_as_value("--content", s)
}

fn parse_quote(s: &str) -> Result<String, String> {
    crate::commands::node::refuse_flag_as_value("--quote", s)
}

pub async fn run(client: &mut NodeClient, action: CommentAction, json: bool) -> Result<()> {
    match action {
        CommentAction::Add(args) => {
            let target = args.node_id.clone();
            let response = client
                .create_comment(CreateCommentRequest {
                    target_id: args.node_id,
                    content: args.content,
                    quote: args.quote,
                    start: None,
                    end: None,
                })
                .await
                .map_err(|status| rule_error(status, "CreateComment"))?
                .into_inner();
            print_written(response, json, |id| {
                format!(
                    "Added comment {id} on node {}",
                    sanitize_for_terminal(&target)
                )
            })
        }
        CommentAction::Reply(args) => {
            let comment = args.comment_id.clone();
            let response = client
                .reply_to_comment(ReplyToCommentRequest {
                    comment_id: args.comment_id,
                    content: args.content,
                })
                .await
                .map_err(|status| rule_error(status, "ReplyToComment"))?
                .into_inner();
            print_written(response, json, |id| {
                format!(
                    "Added reply {id} to comment {}",
                    sanitize_for_terminal(&comment)
                )
            })
        }
        CommentAction::Edit(args) => {
            let response = client
                .edit_comment(EditCommentRequest {
                    id: args.id,
                    content: args.content,
                    version: args.version,
                })
                .await
                .map_err(|status| rule_error(status, "EditComment"))?
                .into_inner();
            print_written(response, json, |id| format!("Edited {id}"))
        }
        CommentAction::Delete(args) => {
            let response = client
                .delete_comment(DeleteCommentRequest {
                    id: args.id,
                    version: args.version,
                })
                .await
                .map_err(|status| rule_error(status, "DeleteComment"))?
                .into_inner();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "id": response.id,
                        "deleted_count": response.deleted_count,
                    }))?
                );
            } else {
                let replies = response.deleted_count.saturating_sub(1);
                let id = sanitize_for_terminal(&response.id);
                match replies {
                    0 => println!("Deleted {id}"),
                    1 => println!("Deleted {id} and its reply"),
                    n => println!("Deleted {id} and its {n} replies"),
                }
            }
            Ok(())
        }
    }
}

/// The comment or reply a write made: the node in JSON, one line otherwise.
fn print_written(
    response: CommentResponse,
    json: bool,
    line: impl FnOnce(String) -> String,
) -> Result<()> {
    let node = response.node.context("daemon returned no comment")?;
    if json {
        return output::print_node(&node, true);
    }
    println!(
        "{} (version {})",
        line(sanitize_for_terminal(&node.id)),
        node.version
    );
    Ok(())
}

/// A refusal by a comment rule, or a node that is not there, is the daemon's
/// message alone: it names the rule.
fn rule_error(status: tonic::Status, rpc: &str) -> anyhow::Error {
    match status.code() {
        tonic::Code::InvalidArgument
        | tonic::Code::NotFound
        | tonic::Code::FailedPrecondition
        | tonic::Code::Aborted => anyhow::anyhow!("{}", status.message()),
        _ => anyhow::Error::new(status).context(format!("{rpc} RPC failed")),
    }
}
