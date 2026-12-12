//! `nodespace query` — structured property queries with comparison operators,
//! and `nodespace query run` — a saved query, run by its id or title.
//!
//! Distinct from `nodespace node query`, which only supports exact-match
//! filters (id/content_contains/title_contains/type). This command exposes
//! the full `execute_query` operator set (equals/contains/gt/lt/gte/lte/in/exists)
//! plus sorting, backed by the same `QueryService` query op the local agent's
//! `search_nodes` tool routes property filters through.
//!
//! Filters and sorting are JSON rather than per-condition flags: a filter
//! item's `value` is free-form (string, number, bool, array — see
//! `AgentFilterItem` in `packages/core/src/ops/query_ops.rs`), which has no
//! natural single-flag representation for every filter type at once.

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use nodespace_daemon::nodespace::{ExecuteQueryRequest, RunSavedQueryRequest};

use crate::commands::node::{emit, ReadArgs};
use crate::output::{self, ReadFormat};
use crate::NodeClient;

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct QueryArgs {
    #[command(subcommand)]
    pub command: Option<QueryCommand>,
    /// Target node type ("task", "text", etc.) or "*" for all types.
    #[arg(long = "type", required = true)]
    pub target_type: Option<String>,
    /// JSON array of filter conditions, e.g.
    /// `[{"type":"property","operator":"equals","property":"status","value":"open"}]`.
    /// Supported types: property, content, metadata, relationship, related, permitted,
    /// checklist.
    /// A relationship filter names a `path` of relationship names and the
    /// `node_id` it must reach, e.g.
    /// `[{"type":"relationship","operator":"equals","path":["child_of"],"node_id":"<id>"}]`.
    /// Supported operators: equals, contains, gt, lt, gte, lte, in, exists.
    /// A property filter on a date field takes `relative_date` in place of
    /// `value` for a date relative to the day the query runs, e.g.
    /// `[{"type":"property","operator":"lte","property":"due_date","relative_date":{"anchor":"today","offset_days":7}}]`.
    /// A relationship filter takes `"anchor": "current_person"` in place of
    /// `node_id` to reach the person using the database, resolved each time
    /// the query runs, e.g.
    /// `[{"type":"relationship","operator":"equals","path":["assignee"],"anchor":"current_person"}]`.
    /// The path `["created_by"]` or `["modified_by"]` with that anchor is the
    /// nodes you created or last modified.
    /// Any filter takes `"negate": true` to keep the nodes it does not hold
    /// for; on a related filter that is "the path reaches no node matching
    /// the nested filter". A property may be a path into an object field's
    /// value or a link field's parts: `"property":"repository.url"` is the
    /// `url` of the link field `repository`, and `repository.title` its title.
    /// A property filter takes `"stored": true` to compare the value each
    /// node stores, not the value it reads as at the queried type: a query for
    /// `task` reads an issue's `changes_requested` as `in_progress`, and with
    /// `stored` it compares as `changes_requested`.
    /// A permitted filter keeps the nodes for which setting `property` to
    /// `value` would not be rejected by a rule, as a dry run of that change
    /// predicts it, e.g.
    /// `[{"type":"permitted","operator":"equals","property":"status","value":"in_progress"}]`.
    /// It is evaluated after the other filters, and sort and limit apply to
    /// what it keeps.
    /// A checklist filter keeps the nodes with a checkbox directly under
    /// them or under their Acceptance Criteria heading, e.g.
    /// `[{"type":"checklist","operator":"exists"}]`.
    #[arg(long)]
    pub filters: Option<String>,
    /// JSON array of sort configs, e.g. `[{"field":"due_date","direction":"desc"}]`.
    /// An enum field sorts in the order its schema declares its values, not
    /// alphabetically.
    #[arg(long)]
    pub sorting: Option<String>,
    /// Max results to return (0 = server default of 50).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..))]
    pub limit: u32,
}

#[derive(Subcommand, Debug)]
pub enum QueryCommand {
    /// Run a saved query node by its id or title, with its stored filters,
    /// sorting and limit. The skills attached to the query come back beside
    /// its nodes.
    Run(RunArgs),
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// The saved query's id, or its title (quoted when it has spaces). A
    /// title must name exactly one saved query.
    pub query: String,
    /// JSON array of filter conditions ANDed with the stored ones for this
    /// run, in the shape `nodespace query --filters` takes. The saved query
    /// is not changed.
    #[arg(long)]
    pub filters: Option<String>,
    /// At most this many results (0 = the query's own limit; a query with
    /// none returns every match, up to the server's cap of 500). It can
    /// lower the stored limit, never raise it.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..))]
    pub limit: u32,
    /// Return each result as `node get` reads it: with its body, the nodes
    /// its type's context paths reach, the skills that apply to it and the
    /// version of that read. A skill several results share is printed once.
    /// The limit applies to the results, and at most 50 come back. Takes
    /// `node get`'s flags, which apply to each result.
    #[arg(long = "with-context")]
    pub with_context: bool,
    #[command(flatten)]
    pub read: ReadArgs,
}

pub async fn run(client: &mut NodeClient, args: QueryArgs, json: bool) -> Result<()> {
    match args.command {
        Some(QueryCommand::Run(run)) => {
            if !run.with_context && run.read.is_set() {
                anyhow::bail!(
                    "--depth, --no-children, --format, --follow, --version-only and --export \
                     say how each result is read, so they take --with-context"
                );
            }
            let response = client
                .run_saved_query(RunSavedQueryRequest {
                    query: run.query,
                    filters_json: run.filters,
                    limit: run.limit,
                    with_context: run.with_context,
                    paths_json: run
                        .with_context
                        .then(|| run.read.paths_json())
                        .transpose()?,
                    depth: run.read.depth(),
                })
                .await
                .map_err(|status| match status.code() {
                    // The message names the path or the depth at fault.
                    tonic::Code::InvalidArgument | tonic::Code::NotFound => {
                        anyhow::anyhow!("{}", status.message())
                    }
                    _ => anyhow::Error::new(status).context("RunSavedQuery RPC failed"),
                })?
                .into_inner();
            if run.with_context {
                let format = ReadFormat::chosen(run.read.format, json)?;
                if run.read.version_only {
                    return emit(
                        &output::render_saved_query_context_versions(&response, format)?,
                        None,
                    );
                }
                return emit(
                    &output::render_saved_query_context_run(&response, format)?,
                    run.read.export.as_deref(),
                );
            }
            output::print_saved_query_run(&response, json)
        }
        None => {
            let limit = args.limit;
            let response = client
                .execute_query(ExecuteQueryRequest {
                    own_scope: false,
                    target_type: args
                        .target_type
                        .context("--type is required: the node type to query, or \"*\"")?,
                    filters_json: args.filters,
                    sorting_json: args.sorting,
                    limit: args.limit,
                })
                .await
                .context("ExecuteQuery RPC failed")?
                .into_inner();
            output::print_node_list_limited(
                &response,
                json,
                output::query_limit_note(response.nodes.len(), limit),
            )
        }
    }
}
