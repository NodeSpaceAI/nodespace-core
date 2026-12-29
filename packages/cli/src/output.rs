//! Output formatters for CLI subcommands.
//!
//! Human-readable mode emits a stable, label-prefixed layout intended for
//! interactive use. JSON mode emits the proto-as-JSON representation so the
//! output is unambiguous and scriptable.

use anyhow::{Context, Result};
use nodespace_daemon::nodespace::{
    BatchSkillComparison, BodyNode, CommentCount, CommentThreadData,
    ConflictRecord as ConflictRecordProto, ContextItem, ContextNode, DeleteNodeResponse,
    DryRunUpdateResponse, GetNodeContextResponse, MatchContext, MergeNodesResponse, NodeBody,
    NodeListResponse, NodeReference, PathNodes, RunSavedQueryResponse, SkillComparison,
};
use std::collections::HashMap;
use std::io::Write;

use crate::commands::skill::{
    announce_attached_skills, attached_skills_json, matched_queries_json, sanitize_for_terminal,
    write_attached_skills,
};
use nodespace_daemon::NodeData;
use nodespace_types::{CreateSchemaOutput, SchemaNode, SchemaUpdateOutput};
use serde_json::{json, Value};

pub fn print_node(node: &NodeData, json: bool) -> Result<()> {
    if json {
        let value = node_to_json(node);
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        write_human_node(&mut std::io::stdout().lock(), node)?;
    }
    Ok(())
}

/// A node a write returned, with the skills closest to it when the write
/// saved a skill's text. In `--json` mode the comparison is the node's
/// `skill_comparison` key, so the output stays one object.
pub fn print_saved_node(
    node: &NodeData,
    comparison: Option<&SkillComparison>,
    json: bool,
) -> Result<()> {
    if json {
        let mut value = node_to_json(node);
        if let (Some(comparison), Some(object)) = (comparison, value.as_object_mut()) {
            object.insert(
                "skill_comparison".to_string(),
                skill_comparison_json(comparison),
            );
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        write_human_node(&mut std::io::stdout().lock(), node)?;
        if let Some(comparison) = comparison {
            for line in skill_comparison_lines(comparison) {
                println!("{line}");
            }
        }
    }
    Ok(())
}

fn skill_comparison_json(comparison: &SkillComparison) -> Value {
    match &comparison.unavailable {
        Some(reason) => json!({ "closest": [], "unavailable": reason }),
        None => json!({
            "closest": comparison
                .closest
                .iter()
                .map(|skill| json!({
                    "id": skill.id,
                    "name": skill.name,
                    "similarity": skill.similarity,
                    "use_for": skill.use_for,
                    "not_for": skill.not_for,
                }))
                .collect::<Vec<_>>(),
        }),
    }
}

/// The skills closest to each skill a batch changed, in `--json` mode: one
/// object per skill, its id beside its comparison in `node update`'s shape.
pub fn batch_skill_comparisons_json(comparisons: &[BatchSkillComparison]) -> Value {
    comparisons
        .iter()
        .map(|c| {
            json!({
                "node_id": c.node_id,
                "skill_comparison": c.comparison.as_ref().map(skill_comparison_json),
            })
        })
        .collect()
}

/// The human lines for the skills closest to each skill a batch changed: a
/// line naming the skill, then its comparison as `node update` prints it,
/// indented. `names` holds the batch's updated nodes as read back, for the
/// skill's name; a skill not among them is named by its id alone.
pub fn batch_skill_comparison_lines(
    comparisons: &[BatchSkillComparison],
    names: &[NodeData],
) -> Vec<String> {
    let clean = sanitize_for_terminal;
    let mut lines = Vec::new();
    for c in comparisons {
        let heading = match names.iter().find(|node| node.id == c.node_id) {
            Some(node) => format!("{} ({}):", clean(&node.content), clean(&c.node_id)),
            None => format!("{}:", clean(&c.node_id)),
        };
        lines.push(heading);
        if let Some(comparison) = &c.comparison {
            lines.extend(
                skill_comparison_lines(comparison)
                    .into_iter()
                    .map(|line| format!("  {line}")),
            );
        }
    }
    lines
}

/// The human lines for a skill comparison. Names and texts come from the
/// graph, so they pass through [`sanitize_for_terminal`].
fn skill_comparison_lines(comparison: &SkillComparison) -> Vec<String> {
    let clean = sanitize_for_terminal;
    if let Some(reason) = &comparison.unavailable {
        return vec![format!("closest skills:  not compared: {}", clean(reason))];
    }
    if comparison.closest.is_empty() {
        return vec!["closest skills:  no other skill to compare".to_string()];
    }
    let mut lines = vec!["closest skills (same role, most similar first):".to_string()];
    for skill in &comparison.closest {
        lines.push(format!(
            "  {:.3}  {} ({})",
            skill.similarity,
            clean(&skill.name),
            clean(&skill.id)
        ));
        lines.push(format!("         use_for: {}", clean(&skill.use_for)));
        if let Some(not_for) = &skill.not_for {
            lines.push(format!("         not_for: {}", clean(not_for)));
        }
    }
    lines
}

/// How many comments and replies are on a node, and how many range comments
/// have lost their highlight, in the CLI's JSON shape.
fn comment_count_json(count: &CommentCount) -> Value {
    json!({
        "comments": count.comments,
        "replies": count.replies,
        "lost_highlights": count.lost_highlights,
    })
}

/// How many comments and replies a node has, as the `comments:` line of a
/// read says it. It never shows their text: `node get --comments` does.
fn comment_count_text(count: &CommentCount) -> String {
    let replies = match count.replies {
        1 => "1 reply".to_string(),
        n => format!("{n} replies"),
    };
    format!("{} ({replies})", count.comments)
}

/// Every comment on a node and the nodes under it, each with its range and
/// replies, in the CLI's JSON shape: a comment is its node's keys, `node_id`
/// (the node it is on), `author` (null when none is recorded), `range` (null
/// for a comment on the whole node) and `replies`, each a reply's node keys
/// and its `author`.
fn comment_threads_json(threads: &[CommentThreadData]) -> Value {
    let with_author = |node: &NodeData, thread: &CommentThreadData| {
        let mut value = node_to_json(node);
        if let Value::Object(map) = &mut value {
            map.insert(
                "author".to_string(),
                thread.authors.get(&node.id).map_or(
                    Value::Null,
                    |author| json!({ "id": author.id, "title": author.title }),
                ),
            );
        }
        value
    };
    threads
        .iter()
        .map(|thread| {
            let mut value = thread
                .comment
                .as_ref()
                .map(|comment| with_author(comment, thread))
                .unwrap_or(Value::Null);
            if let Value::Object(map) = &mut value {
                map.insert(
                    "node_id".to_string(),
                    if thread.target_id.is_empty() {
                        Value::Null
                    } else {
                        Value::String(thread.target_id.clone())
                    },
                );
                map.insert(
                    "range".to_string(),
                    thread.range.as_ref().map_or(Value::Null, |range| {
                        json!({ "start": range.start, "end": range.end, "quote": range.quote })
                    }),
                );
                map.insert(
                    "highlight".to_string(),
                    thread.highlight.as_ref().map_or(Value::Null, |range| {
                        json!({ "start": range.start, "end": range.end, "quote": range.quote })
                    }),
                );
                map.insert(
                    "highlight_lost".to_string(),
                    Value::Bool(thread.highlight_lost),
                );
                map.insert(
                    "replies".to_string(),
                    thread
                        .replies
                        .iter()
                        .map(|reply| with_author(reply, thread))
                        .collect(),
                );
            }
            value
        })
        .collect()
}

/// `  by <person>` when the thread names who wrote `id`, nothing otherwise.
fn by_author(thread: &CommentThreadData, id: &str) -> String {
    thread
        .authors
        .get(id)
        .map(|author| {
            format!(
                "  by {}",
                sanitize_for_terminal(author.title.as_deref().unwrap_or(&author.id))
            )
        })
        .unwrap_or_default()
}

/// Each comment with its id, time, author and quote, its text indented under
/// it, and its replies indented under that. A comment on a node other than
/// `read_id`, the node read, names the node it is on: the first line of its
/// text from `labels` when the read returned it, and its id. A comment or
/// reply with no recorded author shows none. Graph text, so control
/// characters are stripped.
fn comment_thread_lines(
    threads: &[CommentThreadData],
    read_id: &str,
    labels: &HashMap<&str, &str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for thread in threads {
        let Some(comment) = &thread.comment else {
            continue;
        };
        lines.push(String::new());
        lines.push(format!(
            "comment {}  {}{}",
            sanitize_for_terminal(&comment.id),
            sanitize_for_terminal(&comment.created_at),
            by_author(thread, &comment.id)
        ));
        if !thread.target_id.is_empty() && thread.target_id != read_id {
            let id = sanitize_for_terminal(&thread.target_id);
            lines.push(match labels.get(thread.target_id.as_str()) {
                Some(label) => format!("    node: {}  ({id})", node_label(label)),
                None => format!("    node: {id}"),
            });
        }
        if let Some(range) = &thread.range {
            let lost = if thread.highlight_lost {
                "  (highlight lost: the text changed)"
            } else {
                ""
            };
            lines.push(format!(
                "    on: \"{}\"{lost}",
                sanitize_for_terminal(&range.quote)
            ));
        }
        indented(&mut lines, &comment.content, "    ");
        for reply in &thread.replies {
            lines.push(format!(
                "    reply {}  {}{}",
                sanitize_for_terminal(&reply.id),
                sanitize_for_terminal(&reply.created_at),
                by_author(thread, &reply.id)
            ));
            indented(&mut lines, &reply.content, "        ");
        }
    }
    lines
}

/// The first line of a node's text, cut to 80 characters, as a comment
/// names the node it is on.
fn node_label(content: &str) -> String {
    const MAX: usize = 80;
    let clean = sanitize_for_terminal(content);
    let first = clean.lines().next().unwrap_or_default().trim();
    if first.is_empty() {
        return "(empty)".to_string();
    }
    if first.chars().count() <= MAX {
        return first.to_string();
    }
    let cut: String = first.chars().take(MAX).collect();
    format!("{}…", cut.trim_end())
}

/// Each node of a read's body by id, with its text: what a comment on a node
/// under the node read is labelled with.
fn body_labels(body: Option<&NodeBody>) -> HashMap<&str, &str> {
    fn walk<'a>(nodes: &'a [BodyNode], labels: &mut HashMap<&'a str, &'a str>) {
        for node in nodes {
            if let Some(data) = &node.node {
                labels.insert(data.id.as_str(), data.content.as_str());
            }
            walk(&node.children, labels);
        }
    }
    let mut labels = HashMap::new();
    if let Some(body) = body {
        walk(&body.children, &mut labels);
    }
    labels
}

fn indented(lines: &mut Vec<String>, text: &str, indent: &str) {
    let clean = sanitize_for_terminal(text);
    if clean.is_empty() {
        lines.push(format!("{indent}(empty)"));
    }
    for line in clean.lines() {
        lines.push(format!("{indent}{line}"));
    }
}

/// A node's lifecycle as a listing prints it: the stored value, verbatim. For
/// a command that prints its own one-line-per-node listing instead of
/// [`print_node_list`]'s blocks.
pub fn lifecycle_label(node: &NodeData) -> &str {
    &node.lifecycle_status
}

pub fn print_delete(response: &DeleteNodeResponse, json: bool) -> Result<()> {
    if json {
        let value = json!({
            "node_id": response.node_id,
            "existed": response.existed,
            "deleted_count": response.deleted_count,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{}", delete_result_line(response));
    }
    Ok(())
}

/// The human line for a delete result. Title and id come from the graph, so
/// they pass through [`sanitize_for_terminal`].
fn delete_result_line(response: &DeleteNodeResponse) -> String {
    let id = sanitize_for_terminal(&response.node_id);
    if !response.existed {
        format!("Node {id} did not exist (no-op)")
    } else if response.title.is_empty() {
        format!("Deleted node {id}")
    } else {
        format!(
            "Deleted \"{}\" ({id}){}",
            sanitize_for_terminal(&response.title),
            nested_clause(response.deleted_count.saturating_sub(1))
        )
    }
}

/// The headline of a delete preview: what would go, sanitized because the
/// title, id and type come from the graph.
fn delete_preview_headline(response: &DeleteNodeResponse) -> String {
    format!(
        "Would delete \"{}\" ({}, {} v{}){}.",
        sanitize_for_terminal(&response.title),
        sanitize_for_terminal(&response.node_id),
        sanitize_for_terminal(&response.node_type),
        response.version,
        nested_clause(response.descendant_count)
    )
}

/// The first step of a node delete: what it would remove, and the one
/// command that removes exactly that.
///
/// `routing` is the global `--socket`/`--database` flags the preview ran
/// with, repeated so the printed command reaches the same database.
pub fn print_delete_preview(
    response: &DeleteNodeResponse,
    routing: &[String],
    json: bool,
) -> Result<()> {
    if !response.existed {
        return print_delete(response, json);
    }
    let confirm_command = delete_confirm_command(response, routing);
    if json {
        let value = delete_preview_json(response, &confirm_command);
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{}", delete_preview_headline(response));
        for line in delete_preview_footer(response, routing) {
            println!("{line}");
        }
    }
    Ok(())
}

/// The command that deletes exactly the state a preview showed.
pub fn delete_confirm_command(response: &DeleteNodeResponse, routing: &[String]) -> String {
    let mut words = vec!["nodespace".to_string()];
    words.extend(routing.iter().map(|w| shell_quote(w)));
    words.push(format!(
        "node delete {} --version {} --descendants {}",
        shell_quote(&response.node_id),
        response.version,
        response.descendant_count
    ));
    words.join(" ")
}

/// The lines under a delete preview's headline. A plain id gets the command
/// that deletes exactly it. When the id (or a routing word) carries control,
/// bidi or invisible characters no pasteable command is printed: no shell
/// quoting reproduces such a word faithfully across shells, and a pasted
/// command that targets a different id would delete the wrong node.
fn delete_preview_footer(response: &DeleteNodeResponse, routing: &[String]) -> Vec<String> {
    let unsafe_word = |w: &str| sanitize_for_terminal(w) != w || w.contains(['\n', '\t']);
    if unsafe_word(&response.node_id) || routing.iter().any(|w| unsafe_word(w)) {
        return vec![
            "Nothing deleted. The node id contains control characters, so no command is \
             printed. Delete using the exact id from the --json output (its confirm_command)."
                .to_string(),
        ];
    }
    vec![
        "Nothing deleted. To delete exactly this:".to_string(),
        format!("  {}", delete_confirm_command(response, routing)),
    ]
}

/// The `--json` shape of a delete preview — what an agent parses.
pub fn delete_preview_json(response: &DeleteNodeResponse, confirm_command: &str) -> Value {
    json!({
        "node_id": response.node_id,
        "existed": true,
        "deleted": false,
        "title": response.title,
        "node_type": response.node_type,
        "version": response.version,
        "descendant_count": response.descendant_count,
        "confirm_command": confirm_command,
    })
}

/// Quote a word for a POSIX shell line, leaving plain words bare.
fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn nested_clause(count: u64) -> String {
    match count {
        0 => String::new(),
        1 => " and 1 nested node".to_string(),
        n => format!(" and {n} nested nodes"),
    }
}

pub fn print_node_list(response: &NodeListResponse, json: bool) -> Result<()> {
    print_node_list_limited(response, json, None)
}

/// The default number of results a query returns when `--limit` is 0.
pub const DEFAULT_QUERY_LIMIT: u32 = 50;

/// The most rows the daemon returns for one query, whatever `--limit` asks.
pub const MAX_QUERY_LIMIT: u32 = 500;

/// The note for a query whose result filled its limit, so more rows may
/// exist. `limit` is the `--limit` given, 0 meaning the default.
pub fn query_limit_note(returned: usize, limit: u32) -> Option<String> {
    let effective = if limit == 0 {
        DEFAULT_QUERY_LIMIT
    } else {
        limit.min(MAX_QUERY_LIMIT)
    };
    (returned == effective as usize).then(|| {
        format!(
            "The query returned as many results as its limit ({effective}) allows; more may \
             exist. Raise it with --limit."
        )
    })
}

/// [`print_node_list`] with a note, when given, that the result may be cut by
/// its limit: a `limit_note` key in JSON, a trailing line otherwise.
pub fn print_node_list_limited(
    response: &NodeListResponse,
    json: bool,
    limit_note: Option<String>,
) -> Result<()> {
    if json {
        let mut value = json!({
            "count": response.count,
            "collection_id": response.collection_id,
            "nodes": response
                .nodes
                .iter()
                .enumerate()
                .map(|(idx, node)| {
                    let mut value = node_to_json(node);
                    if let Some(context) = response.match_contexts.get(idx) {
                        add_match_context_json(&mut value, context);
                    }
                    value
                })
                .collect::<Vec<_>>(),
        });
        if let Some(note) = &limit_note {
            value["limit_reached"] = json!(true);
            value["limit_note"] = json!(note);
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    if response.nodes.is_empty() {
        println!("No nodes returned (count: 0)");
        return Ok(());
    }

    println!("{} node(s):", response.count);
    let out = &mut std::io::stdout().lock();
    for (idx, node) in response.nodes.iter().enumerate() {
        if idx > 0 {
            writeln!(out)?;
        }
        write_node_fields(out, node)?;
        if let Some(context) = response.match_contexts.get(idx) {
            write_match_context(out, context)?;
        }
        write_node_content(out, node)?;
    }
    if let Some(note) = &limit_note {
        writeln!(out, "\n{note}")?;
    }
    Ok(())
}

/// Adds a match's root (and snippet, when it has one) to its node's JSON:
/// `root: {id, title}` (no `title` for a root of a type that gets none) and
/// `snippet`. Only called for a query that asked for them.
fn add_match_context_json(value: &mut serde_json::Value, context: &MatchContext) {
    let mut root = json!({ "id": context.root_id });
    if let Some(title) = &context.root_title {
        root["title"] = json!(title);
    }
    value["root"] = root;
    if let Some(snippet) = &context.snippet {
        value["snippet"] = json!(snippet);
    }
}

/// A match's root and snippet lines in human mode, under the node's fields.
fn write_match_context(out: &mut impl Write, context: &MatchContext) -> Result<()> {
    let clean = sanitize_for_terminal;
    writeln!(out, "root_id:         {}", clean(&context.root_id))?;
    if let Some(title) = &context.root_title {
        writeln!(out, "root_title:      {}", clean(title))?;
    }
    if let Some(snippet) = &context.snippet {
        writeln!(out, "snippet:         {}", clean(snippet))?;
    }
    Ok(())
}

/// A saved query's result: its nodes, as [`print_node_list`] prints them, and
/// the skills attached to the query node, each inside the banner a skill
/// fetch prints.
pub fn print_saved_query_run(response: &RunSavedQueryResponse, json: bool) -> Result<()> {
    if json {
        let value = saved_query_run_json(response);
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    let out = &mut std::io::stdout();
    let tag = announce_attached_skills(out, &response.skills, &response.schemas)?;
    print_node_list(
        &NodeListResponse {
            nodes: response.nodes.clone(),
            count: response.count,
            collection_id: String::new(),
            match_contexts: Vec::new(),
        },
        false,
    )?;
    if response.limit_reached {
        println!(
            "\nThe run returned as many results as its limit allows; the query may match more."
        );
    }
    note_permitted_unresolved(out, response)?;
    match tag {
        Some(tag) => write_attached_skills(out, &response.skills, &response.schemas, &tag),
        None => Ok(()),
    }
}

/// A saved query's run in the CLI's JSON shape.
fn saved_query_run_json(response: &RunSavedQueryResponse) -> Value {
    let mut value = json!({
        "count": response.count,
        "nodes": response.nodes.iter().map(node_to_json).collect::<Vec<_>>(),
        "attached_skills": attached_skills_json(&response.skills, &response.schemas),
    });
    // Set only when the run returned as many results as its limit allows.
    if response.limit_reached {
        value["limit_reached"] = json!(true);
    }
    note_permitted_unresolved_json(&mut value, response);
    value
}

/// The run a query wait ended on, as [`print_saved_query_run`] prints it,
/// with the ids the result gained and lost since the wait started. Both are
/// empty for a wait that compares with nothing (`not-empty`, `--item`).
pub fn print_query_wait(
    response: &RunSavedQueryResponse,
    gained: &[String],
    lost: &[String],
    json: bool,
) -> Result<()> {
    if json {
        let mut value = saved_query_run_json(response);
        value["gained"] = json!(gained);
        value["lost"] = json!(lost);
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    print_saved_query_run(response, false)?;
    for (label, ids) in [("gained", gained), ("lost", lost)] {
        if !ids.is_empty() {
            println!("\n{label}: {}", sanitize_for_terminal(&ids.join(", ")));
        }
    }
    Ok(())
}

/// Say how many candidates a run's `permitted` filter left out because it
/// could not evaluate the rules for them. Silent when there were none.
fn note_permitted_unresolved(out: &mut impl Write, response: &RunSavedQueryResponse) -> Result<()> {
    if response.permitted_unresolved > 0 {
        writeln!(
            out,
            "\n{} node(s) were left out: the query's permitted filter could not evaluate the \
             rules for them.",
            response.permitted_unresolved
        )?;
    }
    Ok(())
}

/// [`note_permitted_unresolved`] for `--json`: set only when there were some.
fn note_permitted_unresolved_json(value: &mut Value, response: &RunSavedQueryResponse) {
    if response.permitted_unresolved > 0 {
        value["permitted_unresolved"] = json!(response.permitted_unresolved);
    }
}

/// What a dry run of an update found: allowed, or the rule that would refuse
/// the write and its message.
pub fn print_dry_run(response: &DryRunUpdateResponse, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&dry_run_json(response))?);
    } else {
        println!("{}", dry_run_text(response));
    }
    Ok(())
}

/// A dry run's verdict in the CLI's JSON shape. `rejected_by` is set when a
/// rule would reject the change, and `unresolved` when a rule could not be
/// evaluated; neither is set when the change is allowed.
pub fn dry_run_json(response: &DryRunUpdateResponse) -> Value {
    let mut value = json!({
        "dry_run": true,
        "node_id": response.node_id,
        "version": response.version,
        "allowed": response.allowed,
    });
    if !response.allowed {
        let rule = json!({
            "play_id": response.play_id,
            "rule_name": response.rule_name,
        });
        if response.unresolved {
            value["unresolved"] = rule;
            value["unresolved"]["reason"] = json!(response.message);
        } else {
            value["rejected_by"] = rule;
            value["rejected_by"]["message"] = json!(response.message);
        }
    }
    value
}

/// A dry run's verdict as a person reads it, ending with the reminder that
/// nothing was written.
pub fn dry_run_text(response: &DryRunUpdateResponse) -> String {
    let node = sanitize_for_terminal(&response.node_id);
    let verdict = if response.allowed {
        format!(
            "Dry run: allowed. No rule would reject this change to node {node} (version {}).",
            response.version
        )
    } else {
        let rule = sanitize_for_terminal(&response.rule_name);
        let play = sanitize_for_terminal(&response.play_id);
        let message = sanitize_for_terminal(&response.message);
        if response.unresolved {
            format!(
                "Dry run: rejected. Rule '{rule}' (play {play}) could not be evaluated for \
                 node {node}, and the write would fail the same way: {message}"
            )
        } else {
            format!(
                "Dry run: rejected. Rule '{rule}' (play {play}) would reject this change to \
                 node {node}: {message}"
            )
        }
    };
    format!("{verdict}\nNothing was written.")
}

/// The form a node read is printed in: markdown, its body as `node get`
/// writes it with each node's id and version in an HTML comment, or JSON,
/// its body as nested nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ReadFormat {
    Markdown,
    Json,
}

impl ReadFormat {
    /// The form asked for: `--format` when given, else JSON under the global
    /// `--json` and markdown otherwise. `--json` with `--format markdown`
    /// asks for two forms and is refused.
    pub fn chosen(format: Option<ReadFormat>, json: bool) -> Result<ReadFormat> {
        match (format, json) {
            (Some(ReadFormat::Markdown), true) => {
                anyhow::bail!("--json and --format markdown ask for two forms; give one")
            }
            (Some(format), _) => Ok(format),
            (None, true) => Ok(ReadFormat::Json),
            (None, false) => Ok(ReadFormat::Markdown),
        }
    }
}

/// A saved query's result with each item's context: the item with its body,
/// what its type's context paths reach, the skills that apply to it and the
/// version of that read. Each skill is written once, after the items, inside
/// the banner a skill fetch prints; an item names its skills by id.
pub fn render_saved_query_context_run(
    response: &RunSavedQueryResponse,
    format: ReadFormat,
) -> Result<String> {
    if format == ReadFormat::Json {
        let items: Vec<Value> = response
            .items
            .iter()
            .map(|item| {
                let skills: Vec<Value> = item
                    .skills
                    .iter()
                    .map(|skill| {
                        let mut entry = json!({
                            "id": skill.skill_id,
                            "attached_to": skill.attached_to,
                        });
                        if !skill.matched_queries.is_empty() {
                            entry["matched_queries"] = matched_queries_json(&skill.matched_queries);
                        }
                        entry
                    })
                    .collect();
                let mut value = json!({
                    "node": read_node_json(item.node.as_ref(), item.body.as_ref()),
                    "paths": path_groups_json(&item.paths),
                    "skills": skills,
                    "version": item.version,
                });
                if let Some(body) = &item.body {
                    value["body"] = body_json(body);
                }
                value
            })
            .collect();
        let mut value = json!({
            "count": response.count,
            "items": items,
            "attached_skills": attached_skills_json(&response.skills, &response.schemas),
        });
        if response.limit_reached {
            value["limit_reached"] = json!(true);
        }
        note_permitted_unresolved_json(&mut value, response);
        return Ok(format!("{}\n", serde_json::to_string_pretty(&value)?));
    }

    let out = &mut Vec::new();
    let tag = announce_attached_skills(out, &response.skills, &response.schemas)?;
    if response.items.is_empty() {
        writeln!(out, "No nodes returned (count: 0)")?;
    } else {
        writeln!(out, "{} item(s):", response.count)?;
    }
    for (idx, item) in response.items.iter().enumerate() {
        writeln!(out)?;
        writeln!(
            out,
            "--- item {} (context version {}) ---",
            idx + 1,
            item.version
        )?;
        if let Some(node) = &item.node {
            write_read_node(out, node, item.body.as_ref(), None)?;
        }
        write_human_paths(out, &item.paths)?;
        if !item.skills.is_empty() {
            writeln!(out)?;
            writeln!(out, "skills (each printed once, below):")?;
            for skill in &item.skills {
                let mut through: Vec<String> = skill
                    .attached_to
                    .iter()
                    .map(|id| format!("attached to {}", sanitize_for_terminal(id)))
                    .collect();
                through.extend(skill.matched_queries.iter().map(|query| {
                    format!(
                        "matches \"{}\" ({})",
                        sanitize_for_terminal(&query.title),
                        sanitize_for_terminal(&query.id)
                    )
                }));
                writeln!(
                    out,
                    "    skill/{}  {}",
                    sanitize_for_terminal(&skill.skill_id),
                    through.join("; ")
                )?;
            }
        }
    }
    if response.limit_reached {
        writeln!(
            out,
            "\nThe run returned as many items as its limit allows; the query may match more."
        )?;
    }
    note_permitted_unresolved(out, response)?;
    if let Some(tag) = tag {
        write_attached_skills(out, &response.skills, &response.schemas, &tag)?;
    }
    Ok(String::from_utf8(std::mem::take(out))?)
}

/// The version of each item's read alone: one `<id> <version>` line per
/// item, or `{"items": [{"id", "version"}]}`.
pub fn render_saved_query_context_versions(
    response: &RunSavedQueryResponse,
    format: ReadFormat,
) -> Result<String> {
    let item_id = |item: &ContextItem| {
        item.node
            .as_ref()
            .and_then(|node| node.node.as_ref())
            .map(|node| node.id.clone())
            .unwrap_or_default()
    };
    if format == ReadFormat::Json {
        let items: Vec<Value> = response
            .items
            .iter()
            .map(|item| json!({ "id": item_id(item), "version": item.version }))
            .collect();
        return Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&json!({ "items": items }))?
        ));
    }
    Ok(response
        .items
        .iter()
        .map(|item| {
            format!(
                "{} {}\n",
                sanitize_for_terminal(&item_id(item)),
                item.version
            )
        })
        .collect())
}

/// What each path of a context read reached, in the CLI's JSON shape.
fn path_groups_json(paths: &[PathNodes]) -> Vec<Value> {
    paths
        .iter()
        .map(|reached| {
            let mut group = json!({
                "path": reached.path,
                "count": reached.nodes.len(),
                "nodes": reached.nodes.iter().map(context_node_to_json).collect::<Vec<_>>(),
            });
            // Set only when the path reached more nodes than one read
            // returns.
            if reached.limit_reached {
                group["limit_reached"] = json!(true);
            }
            group
        })
        .collect()
}

fn write_human_paths(out: &mut impl Write, paths: &[PathNodes]) -> Result<()> {
    for reached in paths {
        writeln!(out)?;
        writeln!(
            out,
            "path {} ({} node(s){}):",
            sanitize_for_terminal(&reached.path),
            reached.nodes.len(),
            if reached.limit_reached {
                "; the path reaches more, these are the first"
            } else {
                ""
            }
        )?;
        for (idx, node) in reached.nodes.iter().enumerate() {
            if idx > 0 {
                writeln!(out)?;
            }
            write_human_context_node(out, node)?;
        }
    }
    Ok(())
}

/// A node a path reached, in the CLI's JSON shape: the node's own keys, and
/// `checkboxes` for its direct checkbox children.
fn context_node_to_json(node: &ContextNode) -> Value {
    let mut value = node.node.as_ref().map(node_to_json).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.insert(
            "checkboxes".to_string(),
            node.checkboxes.iter().map(node_to_json).collect(),
        );
    }
    value
}

/// The node read, in the CLI's JSON shape: the node's own keys, and
/// `children` for its body as nested nodes when the body was read.
fn read_node_json(node: Option<&ContextNode>, body: Option<&NodeBody>) -> Value {
    fn nested(nodes: &[BodyNode]) -> Value {
        nodes
            .iter()
            .map(|body_node| {
                let mut value = body_node
                    .node
                    .as_ref()
                    .map(node_to_json)
                    .unwrap_or(Value::Null);
                if let Value::Object(map) = &mut value {
                    map.insert("children".to_string(), nested(&body_node.children));
                }
                value
            })
            .collect()
    }
    let mut value = node
        .and_then(|node| node.node.as_ref())
        .map(node_to_json)
        .unwrap_or(Value::Null);
    if let (Value::Object(map), Some(body)) = (&mut value, body) {
        map.insert("children".to_string(), nested(&body.children));
    }
    value
}

/// How much of the body a read returned, in the CLI's JSON shape.
fn body_json(body: &NodeBody) -> Value {
    json!({
        "node_count": body.node_count,
        "depth_reached": body.depth_reached,
        "limit_reached": body.limit_reached,
    })
}

fn write_human_context_node(out: &mut impl Write, node: &ContextNode) -> Result<()> {
    if let Some(data) = &node.node {
        write_human_node(out, data)?;
    }
    if !node.checkboxes.is_empty() {
        writeln!(out, "checkboxes:")?;
        // Graph text, like a skill's: control characters are stripped, and a
        // continuation line stays indented under its item.
        for checkbox in &node.checkboxes {
            let content = sanitize_for_terminal(&checkbox.content);
            let mut lines = content.lines();
            writeln!(
                out,
                "    {}  ({})",
                lines.next().unwrap_or_default(),
                sanitize_for_terminal(&checkbox.id)
            )?;
            for line in lines {
                writeln!(out, "      {line}")?;
            }
        }
    }
    Ok(())
}

/// The node read: its fields, then its body as markdown, each node under an
/// HTML comment with its id and version; with no body, its content.
fn write_read_node(
    out: &mut impl Write,
    node: &ContextNode,
    body: Option<&NodeBody>,
    comments: Option<&CommentCount>,
) -> Result<()> {
    let Some(data) = &node.node else {
        return Ok(());
    };
    write_node_fields(out, data)?;
    // With the node's fields, so it is never read as part of its text.
    if let Some(comments) = comments {
        writeln!(out, "comments:        {}", comment_count_text(comments))?;
        if comments.lost_highlights > 0 {
            writeln!(out, "highlights lost: {}", comments.lost_highlights)?;
        }
    }
    let Some(body) = body else {
        return write_node_content(out, data);
    };
    writeln!(out)?;
    // Graph text: control characters are stripped.
    write!(out, "{}", sanitize_for_terminal(body.markdown.trim_end()))?;
    writeln!(out)?;
    if body.depth_reached {
        writeln!(
            out,
            "\n(The body goes deeper than this read: read it with a larger --depth to see more.)"
        )?;
    }
    if body.limit_reached {
        writeln!(
            out,
            "\n(The body holds more than one read returns: these are its first {} nodes.)",
            body.node_count
        )?;
    }
    Ok(())
}

/// What the node read mentions, as `{id, title, type}` and nothing of the
/// targets' content.
fn mentions_json(mentions: &[NodeReference]) -> Value {
    mentions
        .iter()
        .map(|mention| {
            json!({
                "id": mention.id,
                "title": mention.title,
                "type": mention.node_type,
            })
        })
        .collect()
}

/// One line per mentioned node: title, type and id. Graph text, so control
/// characters are stripped.
fn write_human_mentions(out: &mut impl Write, response: &GetNodeContextResponse) -> Result<()> {
    if response.mentions.is_empty() {
        return Ok(());
    }
    writeln!(out)?;
    writeln!(
        out,
        "mentions ({}{}):",
        response.mentions.len(),
        if response.mentions_limit_reached {
            "; the node mentions more, these are the first"
        } else {
            ""
        }
    )?;
    for mention in &response.mentions {
        writeln!(
            out,
            "    {}  [{}]  ({})",
            sanitize_for_terminal(mention.title.as_deref().unwrap_or("(untitled)")),
            sanitize_for_terminal(&mention.node_type),
            sanitize_for_terminal(&mention.id)
        )?;
    }
    Ok(())
}

/// A node read with its body, the nodes its paths reach, grouped by path,
/// and the skills that apply to it, each inside the banner a skill fetch
/// prints.
/// `comments` are the comments on the node and on the nodes under it when
/// they were asked for: the read always carries how many are on the node
/// itself, and never their text.
pub fn render_node_read(
    response: &GetNodeContextResponse,
    comments: Option<&[CommentThreadData]>,
    format: ReadFormat,
) -> Result<String> {
    let node = response.node.as_ref().context("daemon returned no node")?;
    if format == ReadFormat::Json {
        let mut value = json!({
            "node": read_node_json(Some(node), response.body.as_ref()),
            "paths": path_groups_json(&response.paths),
            "mentions": mentions_json(&response.mentions),
            "mentions_limit_reached": response.mentions_limit_reached,
            "comment_count": comment_count_json(&response.comments.unwrap_or_default()),
            "attached_skills": attached_skills_json(&response.skills, &response.schemas),
            "version": response.version,
        });
        if let Some(body) = &response.body {
            value["body"] = body_json(body);
        }
        if let Some(comments) = comments {
            value["comments"] = comment_threads_json(comments);
        }
        return Ok(format!("{}\n", serde_json::to_string_pretty(&value)?));
    }

    let out = &mut Vec::new();
    let tag = announce_attached_skills(out, &response.skills, &response.schemas)?;
    // The daemon computed it, so it is written ahead of anything read from
    // the graph.
    writeln!(out, "context version: {}\n", response.version)?;
    write_read_node(
        out,
        node,
        response.body.as_ref(),
        Some(&response.comments.unwrap_or_default()),
    )?;
    if let Some(comments) = comments {
        let read_id = node.node.as_ref().map_or("", |data| data.id.as_str());
        let labels = body_labels(response.body.as_ref());
        for line in comment_thread_lines(comments, read_id, &labels) {
            writeln!(out, "{line}")?;
        }
    }
    write_human_mentions(out, response)?;
    write_human_paths(out, &response.paths)?;
    if let Some(tag) = tag {
        write_attached_skills(out, &response.skills, &response.schemas, &tag)?;
    }
    Ok(String::from_utf8(std::mem::take(out))?)
}

/// A node read as `node get` prints it, on stdout.
pub fn print_node_read(response: &GetNodeContextResponse, json: bool) -> Result<()> {
    let format = if json {
        ReadFormat::Json
    } else {
        ReadFormat::Markdown
    };
    print!("{}", render_node_read(response, None, format)?);
    Ok(())
}

/// The version of a node read, alone: what a client compares with the one it
/// holds to learn whether anything the read returns has changed.
pub fn render_node_read_version(
    response: &GetNodeContextResponse,
    format: ReadFormat,
) -> Result<String> {
    Ok(match format {
        ReadFormat::Json => format!(
            "{}\n",
            serde_json::to_string_pretty(&json!({ "version": response.version }))?
        ),
        ReadFormat::Markdown => format!("{}\n", response.version),
    })
}

/// One node in human mode: its fields, then its content. Everything read
/// from the graph is passed through [`sanitize_for_terminal`]: a node's text
/// can carry terminal control sequences, and some commands print it beside a
/// provenance tag line that such a sequence could redraw. JSON mode is left
/// lossless.
fn write_human_node(out: &mut impl Write, node: &NodeData) -> Result<()> {
    write_node_fields(out, node)?;
    write_node_content(out, node)
}

/// A node's content, and its aggregated markdown when it carries one, under
/// its fields.
fn write_node_content(out: &mut impl Write, node: &NodeData) -> Result<()> {
    let clean = sanitize_for_terminal;
    writeln!(out, "content:")?;
    for line in clean(&node.content).lines() {
        writeln!(out, "    {}", line)?;
    }
    if node.content.is_empty() {
        writeln!(out, "    (empty)")?;
    }
    if !node.markdown.is_empty() {
        writeln!(out, "markdown:")?;
        for line in clean(&node.markdown).lines() {
            writeln!(out, "    {}", line)?;
        }
    }
    Ok(())
}

/// A node's fields in human mode, everything but its content.
fn write_node_fields(out: &mut impl Write, node: &NodeData) -> Result<()> {
    let clean = sanitize_for_terminal;
    writeln!(out, "id:              {}", clean(&node.id))?;
    writeln!(out, "type:            {}", clean(&node.node_type))?;
    // Absent (this node type never gets one, e.g. `date`/`schema`) is
    // distinct from present-but-empty (a title_template whose fields are all
    // still blank) — only the former omits the line; the latter still prints,
    // just with nothing after the label.
    if let Some(title) = &node.title {
        writeln!(out, "title:           {}", clean(title))?;
    }
    writeln!(out, "version:         {}", node.version)?;
    writeln!(out, "lifecycle:       {}", clean(&node.lifecycle_status))?;
    writeln!(out, "created_at:      {}", clean(&node.created_at))?;
    writeln!(out, "modified_at:     {}", clean(&node.modified_at))?;
    // Flattened for the same reason as JSON mode: the schema-id nesting is a
    // storage detail and must not surface anywhere on the CLI.
    let properties = properties_to_json(node);
    // Object is the flattened shape; String only the malformed-JSON fallback.
    // Any other variant is unreachable, but print rather than silently drop it.
    let has_properties = match &properties {
        serde_json::Value::Object(map) => !map.is_empty(),
        serde_json::Value::String(s) => !s.is_empty() && s != "{}",
        _ => true,
    };
    if has_properties {
        writeln!(out, "properties:      {}", clean(&properties.to_string()))?;
    }
    Ok(())
}

/// A schema in the CLI's shape: the typed `SchemaNode` with its top-level keys
/// in snake_case, like every other CLI payload.
///
/// The keys are the ones `schema create` and `schema update` take
/// (`fields`, `custom_fields`, `relationships`, `extends`, `abstract`, `children`, `parent`,
/// `title_template`, `properties_header_summary_template`), so what a caller
/// reads here is what it writes there. Field and relationship entries keep
/// their camelCase metadata keys on both sides.
pub fn schema_to_json(schema: &SchemaNode) -> Value {
    // Destructured in full, so a field added to `SchemaNode` fails to compile
    // here until the CLI says how it prints.
    let SchemaNode {
        envelope,
        is_core,
        is_abstract,
        extends,
        children,
        parent,
        schema_version,
        fields,
        custom_fields,
        relationships,
        title_template,
        properties_header_summary_template,
        context_paths,
    } = schema;

    let mut value = json!({
        "id": envelope.id,
        "node_type": envelope.node_type,
        "content": envelope.content,
        "version": envelope.version,
        "lifecycle_status": envelope.lifecycle_status,
        "created_at": envelope.created_at,
        "modified_at": envelope.modified_at,
        "is_core": is_core,
        "schema_version": schema_version,
        "fields": fields,
        "relationships": relationships,
    });
    // Omitted when they declare nothing, as on the wire. A built-in type's
    // `custom_fields` are the ones users added (ADR-112), apart from `fields`.
    if !custom_fields.is_empty() {
        value["custom_fields"] = json!(custom_fields);
    }
    if *is_abstract {
        value["abstract"] = json!(true);
    }
    if let Some(parent_type) = extends {
        value["extends"] = json!(parent_type);
    }
    if !children.is_any() {
        value["children"] = json!(children);
    }
    if !parent.is_any() {
        value["parent"] = json!(parent);
    }
    if let Some(template) = title_template {
        value["title_template"] = json!(template);
    }
    if let Some(template) = properties_header_summary_template {
        value["properties_header_summary_template"] = json!(template);
    }
    // In the dotted form `add_context_paths` and `node get --follow` take.
    if !context_paths.is_empty() {
        value["context_paths"] = context_paths.iter().map(ToString::to_string).collect();
    }
    value
}

/// The JSON `schema create` prints: the created schema under the keys
/// `schema get` reads one with, plus the `description` written and any
/// `warnings`.
pub fn schema_created_to_json(created: &CreateSchemaOutput) -> Value {
    // Destructured in full, so a field added to `CreateSchemaOutput` fails to
    // compile here until the CLI says how it prints.
    let CreateSchemaOutput {
        schema_id,
        is_core,
        version,
        description,
        fields,
        extends,
        relationships,
        warnings,
    } = created;

    let mut value = json!({
        "id": schema_id,
        "is_core": is_core,
        "schema_version": version,
        "description": description,
        "fields": fields,
        "relationships": relationships,
    });
    if let Some(parent_type) = extends {
        value["extends"] = json!(parent_type);
    }
    if let Some(warnings) = warnings {
        value["warnings"] = json!(warnings);
    }
    value
}

pub fn print_schema_created(result_json: &str, json: bool) -> Result<()> {
    println!("{}", render_schema_created(result_json, json)?);
    Ok(())
}

/// What `schema create` prints: the JSON object with `--json`, a short
/// summary without.
fn render_schema_created(result_json: &str, json: bool) -> Result<String> {
    let created: CreateSchemaOutput =
        serde_json::from_str(result_json).context("daemon returned a malformed create result")?;
    if json {
        return Ok(serde_json::to_string_pretty(&schema_created_to_json(
            &created,
        ))?);
    }

    let clean = sanitize_for_terminal;
    let mut lines = vec![format!("Created schema {}", clean(&created.schema_id))];
    if let Some(parent_type) = &created.extends {
        lines.push(format!("extends:         {}", clean(parent_type)));
    }
    lines.push("fields:".to_string());
    if created.fields.is_empty() {
        lines.push("    (none)".to_string());
    }
    for field in &created.fields {
        lines.push(format!(
            "    {}: {}",
            clean(&field.name),
            clean(&field.field_type.to_string())
        ));
    }
    if !created.relationships.is_empty() {
        lines.push("relationships:".to_string());
        for relationship in &created.relationships {
            lines.push(format!(
                "    {} -> {} (reverse: {})",
                clean(&relationship.name),
                clean(relationship.target_type.as_deref().unwrap_or("*")),
                clean(&relationship.reverse_name)
            ));
        }
    }
    for warning in created.warnings.iter().flatten() {
        lines.push(format!("warning: {}", clean(warning)));
    }
    Ok(lines.join("\n"))
}

/// The JSON `schema update` prints: what the update changed, in snake_case.
/// A count is present only for a kind of change the update made.
pub fn schema_updated_to_json(updated: &SchemaUpdateOutput) -> Value {
    let mut value = json!({ "id": updated.schema_id, "success": updated.success });
    for (key, count) in schema_update_counts(updated) {
        value[key] = json!(count);
    }
    if let Some(plays) = &updated.affected_plays {
        value["affected_plays"] = json!(plays);
    }
    if let Some(paths) = &updated.stranded_context_paths {
        value["stranded_context_paths"] = json!(paths);
    }
    value
}

/// Each kind of change an update made, keyed as the JSON output names it.
fn schema_update_counts(updated: &SchemaUpdateOutput) -> Vec<(&'static str, usize)> {
    // Destructured in full, so a field added to `SchemaUpdateOutput` fails to
    // compile here until the CLI says how it prints.
    let SchemaUpdateOutput {
        schema_id: _,
        success: _,
        fields_added,
        fields_removed,
        fields_renamed,
        field_values_added,
        relationships_added,
        relationships_removed,
        context_paths_added,
        context_paths_removed,
        stranded_context_paths: _,
        affected_plays: _,
    } = updated;

    [
        ("fields_added", fields_added),
        ("fields_removed", fields_removed),
        ("fields_renamed", fields_renamed),
        ("field_values_added", field_values_added),
        ("relationships_added", relationships_added),
        ("relationships_removed", relationships_removed),
        ("context_paths_added", context_paths_added),
        ("context_paths_removed", context_paths_removed),
    ]
    .into_iter()
    .filter_map(|(key, count)| Some((key, (*count)?)))
    .collect()
}

pub fn print_schema_updated(result_json: &str, json: bool) -> Result<()> {
    println!("{}", render_schema_updated(result_json, json)?);
    Ok(())
}

/// What `schema update` prints: the JSON object with `--json`, a short
/// summary without.
fn render_schema_updated(result_json: &str, json: bool) -> Result<String> {
    let updated: SchemaUpdateOutput =
        serde_json::from_str(result_json).context("daemon returned a malformed update result")?;
    if json {
        return Ok(serde_json::to_string_pretty(&schema_updated_to_json(
            &updated,
        ))?);
    }

    let clean = sanitize_for_terminal;
    let mut lines = vec![format!("Updated schema {}", clean(&updated.schema_id))];
    for (key, count) in schema_update_counts(&updated) {
        lines.push(format!("    {}: {count}", key.replace('_', " ")));
    }
    for play in updated.affected_plays.iter().flatten() {
        lines.push(format!("affected play: {}", clean(play)));
    }
    for path in updated.stranded_context_paths.iter().flatten() {
        lines.push(format!(
            "stranded context path (no longer resolves; remove it with remove_context_paths): {}",
            clean(path)
        ));
    }
    Ok(lines.join("\n"))
}

/// Decode a schema read's JSON-encoded `SchemaNode`.
fn parse_schema(schema_json: &str) -> Result<SchemaNode> {
    serde_json::from_str(schema_json).context("daemon returned a malformed schema")
}

pub fn print_schema(schema_json: &str, json: bool) -> Result<()> {
    let schema = parse_schema(schema_json)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&schema_to_json(&schema))?
        );
    } else {
        write_human_schema(&schema);
    }
    Ok(())
}

pub fn print_schema_list(schemas_json: &[String], json: bool) -> Result<()> {
    let schemas = schemas_json
        .iter()
        .map(|schema_json| parse_schema(schema_json))
        .collect::<Result<Vec<_>>>()?;

    if json {
        let value = json!({
            "count": schemas.len(),
            "schemas": schemas.iter().map(schema_to_json).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    if schemas.is_empty() {
        println!("No schemas returned (count: 0)");
        return Ok(());
    }

    println!("{} schema(s):", schemas.len());
    for (idx, schema) in schemas.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        write_human_schema(schema);
    }
    Ok(())
}

fn write_human_schema(schema: &SchemaNode) {
    print!("{}", format_human_schema(schema));
}

/// The human layout of a schema. The name and templates come from the graph,
/// so they pass through [`sanitize_for_terminal`].
fn format_human_schema(schema: &SchemaNode) -> String {
    use std::fmt::Write as _;
    let clean = sanitize_for_terminal;
    let mut out = String::new();
    let _ = writeln!(out, "id:              {}", clean(&schema.envelope.id));
    let _ = writeln!(out, "name:            {}", clean(&schema.envelope.content));
    let _ = writeln!(out, "version:         {}", schema.envelope.version);
    let _ = writeln!(out, "core:            {}", schema.is_core);
    if schema.is_abstract {
        let _ = writeln!(out, "abstract:        true");
    }
    if let Some(parent) = &schema.extends {
        let _ = writeln!(out, "extends:         {}", clean(parent));
    }
    if !schema.children.is_any() {
        let _ = writeln!(out, "children:        {}", json!(schema.children));
    }
    if !schema.parent.is_any() {
        let _ = writeln!(out, "parent:          {}", json!(schema.parent));
    }
    if let Some(template) = &schema.title_template {
        let _ = writeln!(out, "title_template:  {}", clean(template));
    }
    if let Some(template) = &schema.properties_header_summary_template {
        let _ = writeln!(out, "summary_template: {}", clean(template));
    }
    let _ = writeln!(out, "fields:");
    if schema.fields.is_empty() {
        let _ = writeln!(out, "    (none)");
    }
    for field in &schema.fields {
        let _ = writeln!(
            out,
            "    {}: {}",
            clean(&field.name),
            clean(&field.field_type.to_string())
        );
    }
    if !schema.custom_fields.is_empty() {
        let _ = writeln!(out, "custom_fields:");
        for field in &schema.custom_fields {
            let _ = writeln!(
                out,
                "    {}: {}",
                clean(&field.name),
                clean(&field.field_type.to_string())
            );
        }
    }
    if !schema.relationships.is_empty() {
        let _ = writeln!(out, "relationships:");
        for rel in &schema.relationships {
            let _ = writeln!(
                out,
                "    {} -> {} (reverse: {})",
                clean(&rel.name),
                clean(rel.target_type.as_deref().unwrap_or("*")),
                clean(&rel.reverse_name)
            );
        }
    }
    if !schema.context_paths.is_empty() {
        let _ = writeln!(out, "context_paths:");
        for path in &schema.context_paths {
            let _ = writeln!(out, "    {}", clean(&path.to_string()));
        }
    }
    out
}

/// Parse the wire `properties` string into the flat API shape.
///
/// Storage nests properties under the schema id: `{"task": {"status": "open"}}`.
/// That nesting is a storage-layer concern and must never be observable on the
/// CLI surface — writes (`--property status=…`) and filters
/// (`{"property":"status"}`) already take bare field names, so reads emit bare
/// names too. A consumer can then `jq '.properties.status'` with no second
/// parse and no knowledge of the schema id.
///
/// The rule itself lives in `nodespace_types::flatten_namespaced_properties`,
/// shared with the `Node`-based frontend path so the two cannot drift. This
/// wrapper exists only because the CLI holds the gRPC `NodeData`, whose
/// `properties` is a JSON-encoded string (see `node_service.proto`).
///
/// Falls back to the raw string if it doesn't parse; in practice this branch is
/// unreachable because the daemon serializes via `serde_json::Value::to_string`,
/// but we'd rather degrade than panic if that contract ever breaks.
fn properties_to_json(node: &NodeData) -> serde_json::Value {
    match serde_json::from_str::<serde_json::Value>(&node.properties) {
        Ok(parsed) => nodespace_types::flatten_namespaced_properties(&parsed, &node.node_type),
        Err(_) => serde_json::Value::String(node.properties.clone()),
    }
}

/// Re-key one node of a `GetRelatedNodes` payload into the CLI's node shape.
///
/// `relationship get` is the one read path whose nodes the daemon serializes
/// itself, so they arrive in the frontend's typed shape: camelCase keys, an
/// injected `uri`, and for `task`/`ai-chat` type-specific fields promoted to
/// the top level. Every other command emits [`node_to_json`]'s snake_case
/// shape. Two shapes on one CLI surface is the same defect as two property
/// layouts — a consumer would have to know which command it called before it
/// could read `node_type` — so this maps the typed shape onto the CLI's.
///
/// Only the keys the CLI's own shape defines are re-keyed; promoted typed
/// fields and `uri` are dropped, since `properties` already carries the
/// promoted values and no other command emits a `uri`. Unrecognized keys pass
/// through untouched rather than being silently discarded.
pub fn related_node_to_json(node: &serde_json::Value) -> serde_json::Value {
    let Some(obj) = node.as_object() else {
        return node.clone();
    };

    // Every `Node` field that `rename_all = "camelCase"` spells differently
    // from the CLI's snake_case shape (see `nodespace_types::Node`).
    const RENAMES: &[(&str, &str)] = &[
        ("nodeType", "node_type"),
        ("createdAt", "created_at"),
        ("modifiedAt", "modified_at"),
        ("lifecycleStatus", "lifecycle_status"),
        ("mentionedIn", "mentioned_in"),
    ];
    // Keys that are node fields in their own right. Anything else at the top
    // level is a field the typed conversion promoted out of `properties`.
    //
    // The first eight are exactly what `node_to_json` emits, so the two shapes
    // agree on every key a consumer can rely on. The last three are `Node`
    // fields absent from the gRPC `NodeData` that `node_to_json` builds from:
    // they are listed so that IF the daemon ever populates them they stay
    // top-level rather than being misfiled as stored properties. Today the
    // store leaves `mentions`/`mentioned_in` empty and both are
    // `skip_serializing_if = "Vec::is_empty"`, so only `title` occurs in
    // practice.
    const CLI_KEYS: &[&str] = &[
        "id",
        "node_type",
        "content",
        "properties",
        "version",
        "lifecycle_status",
        "created_at",
        "modified_at",
        "title",
        "mentions",
        "mentioned_in",
    ];

    let mut out = serde_json::Map::with_capacity(obj.len());
    let mut promoted = serde_json::Map::new();
    for (key, value) in obj {
        // No other command emits a `uri`.
        if key == "uri" {
            continue;
        }
        let mapped = RENAMES
            .iter()
            .find(|(from, _)| from == key)
            .map(|(_, to)| (*to).to_string())
            .unwrap_or_else(|| key.clone());
        if CLI_KEYS.contains(&mapped.as_str()) {
            out.insert(mapped, value.clone());
        } else {
            promoted.insert(mapped, value.clone());
        }
    }

    // Fold promoted fields back under `properties`. The typed conversion moves
    // a core type's fields out of `properties` entirely (`task.due_date`
    // travels as the top-level `dueDate`), so they are restored under their
    // storage keys — the CLI's shape, which every other command emits and
    // which `--property` writes back. Those keys are then no longer
    // "promoted" leftovers.
    //
    // Any other unrecognized top-level key is folded in under its own name:
    // `node_to_typed_value` can synthesize a value that was never stored —
    // `task_node_to_value` defaults an absent `status` to "open" — so dropping
    // it outright would lose a field `properties` does not carry. Stored
    // values win: a key already in `properties` is the real one.
    let flat = nodespace_types::flat_properties_view(node);
    if let Some(node_type) = obj.get("nodeType").and_then(|v| v.as_str()) {
        for field in nodespace_types::promoted_fields(node_type) {
            promoted.remove(field.wire);
        }
    }
    out.insert("properties".to_string(), flat);
    if !promoted.is_empty() {
        let props = out
            .entry("properties".to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let Some(props_obj) = props.as_object_mut() {
            for (key, value) in promoted {
                props_obj.entry(key).or_insert(value);
            }
        }
    }
    serde_json::Value::Object(out)
}

pub fn node_to_json(node: &NodeData) -> serde_json::Value {
    // properties is a JSON-encoded string on the wire — inline it as nested
    // JSON so scripts can `jq '.properties.foo'` without a second parse.
    let properties = properties_to_json(node);

    let mut value = json!({
        "id": node.id,
        "node_type": node.node_type,
        "content": node.content,
        "properties": properties,
        "version": node.version,
        "lifecycle_status": node.lifecycle_status,
        "created_at": node.created_at,
        "modified_at": node.modified_at,
    });
    // Only present when this node type actually gets a title (see
    // `NodeData.title`'s doc comment in node_service.proto) — omitted rather
    // than emitted `null`, matching `nodespace_types::Node`'s own
    // `skip_serializing_if = "Option::is_none"` so the CLI's JSON shape and
    // the Tauri app's JSON shape agree on presence, not just on the value
    // when present. A present-but-empty title (a title_template whose fields
    // are all still blank) DOES appear, as `""` — only absence is omitted.
    if let Some(title) = &node.title {
        value["title"] = json!(title);
    }
    // Only present when the request opted in (e.g. `search --include-content`)
    // — omitted rather than emitted empty, so scripts that don't ask for it
    // see the same node shape as every other command.
    if !node.markdown.is_empty() {
        value["markdown"] = json!(node.markdown);
    }
    value
}

/// Parse a conflict's `detail`/`resolution` wire strings (JSON-encoded, per
/// `node_service.proto`'s `ConflictRecord`) into real JSON, mirroring
/// `properties_to_json`'s reason for existing: a consumer should never have
/// to double-decode a nested JSON string.
pub fn conflict_to_json(record: &ConflictRecordProto) -> serde_json::Value {
    let detail: serde_json::Value =
        serde_json::from_str(&record.detail).unwrap_or_else(|_| json!(record.detail));
    let resolution = record
        .resolution
        .as_ref()
        .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap_or_else(|_| json!(s)));

    json!({
        "id": record.id,
        "kind": record.kind,
        "node_ids": record.node_ids,
        "detail": detail,
        "status": record.status,
        "detected_at": record.detected_at,
        "detected_by": record.detected_by,
        "occurrences": record.occurrences,
        "last_seen_at": record.last_seen_at,
        "resolved_at": record.resolved_at,
        "resolution": resolution,
    })
}

pub fn print_conflict(record: &ConflictRecordProto, json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&conflict_to_json(record))?
        );
    } else {
        write_human_conflict(record);
    }
    Ok(())
}

pub fn print_conflict_list(records: &[ConflictRecordProto], json: bool) -> Result<()> {
    if json {
        let value = json!({
            "count": records.len(),
            "conflicts": records.iter().map(conflict_to_json).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    if records.is_empty() {
        println!("No conflicts returned (count: 0)");
        return Ok(());
    }

    println!("{} conflict(s):", records.len());
    for (idx, record) in records.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        write_human_conflict(record);
    }
    Ok(())
}

fn write_human_conflict(record: &ConflictRecordProto) {
    print!("{}", format_human_conflict(record));
}

/// The human layout of a conflict. Ids, kind, status and timestamps are
/// graph or peer supplied, so they pass through [`sanitize_for_terminal`];
/// `detail` and `resolution` print as JSON, which escapes control characters.
fn format_human_conflict(record: &ConflictRecordProto) -> String {
    use std::fmt::Write as _;
    let clean = sanitize_for_terminal;
    let mut out = String::new();
    let _ = writeln!(out, "id:              {}", clean(&record.id));
    let _ = writeln!(out, "kind:            {}", clean(&record.kind));
    let _ = writeln!(out, "status:          {}", clean(&record.status));
    let _ = writeln!(
        out,
        "node_ids:        {}",
        clean(&record.node_ids.join(", "))
    );
    let _ = writeln!(out, "detected_at:     {}", clean(&record.detected_at));
    if let Some(by) = &record.detected_by {
        let _ = writeln!(out, "detected_by:     {}", clean(by));
    }
    let _ = writeln!(out, "occurrences:     {}", record.occurrences);
    let _ = writeln!(out, "last_seen_at:    {}", clean(&record.last_seen_at));
    let detail: serde_json::Value =
        serde_json::from_str(&record.detail).unwrap_or_else(|_| json!(record.detail));
    let _ = writeln!(out, "detail:          {}", clean(&detail.to_string()));
    if let Some(resolved_at) = &record.resolved_at {
        let _ = writeln!(out, "resolved_at:     {}", clean(resolved_at));
    }
    if let Some(resolution) = &record.resolution {
        let resolution: serde_json::Value =
            serde_json::from_str(resolution).unwrap_or_else(|_| json!(resolution));
        let _ = writeln!(out, "resolution:      {}", clean(&resolution.to_string()));
    }
    out
}

pub fn print_merge_outcome(response: &MergeNodesResponse, json: bool) -> Result<()> {
    if json {
        let value = json!({
            "survivor_id": response.survivor_id,
            "loser_id": response.loser_id,
            "properties_merged": response.properties_merged,
            "edges_repointed": response.edges_repointed,
            "edges_dropped": response.edges_dropped,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{}", merge_outcome_line(response));
    }
    Ok(())
}

/// The human line for a merge; the ids come from the graph.
fn merge_outcome_line(response: &MergeNodesResponse) -> String {
    format!(
        "Merged {} into {}: {} propert{} merged, {} edge{} re-pointed, {} edge{} dropped",
        sanitize_for_terminal(&response.loser_id),
        sanitize_for_terminal(&response.survivor_id),
        response.properties_merged,
        if response.properties_merged == 1 {
            "y"
        } else {
            "ies"
        },
        response.edges_repointed,
        if response.edges_repointed == 1 {
            ""
        } else {
            "s"
        },
        response.edges_dropped,
        if response.edges_dropped == 1 { "" } else { "s" },
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn query_limit_note_fires_only_when_the_limit_is_filled() {
        assert!(super::query_limit_note(50, 0).is_some_and(|n| n.contains("--limit")));
        assert!(super::query_limit_note(49, 0).is_none());
        assert!(super::query_limit_note(10, 10).is_some_and(|n| n.contains("(10)")));
        assert!(super::query_limit_note(3, 10).is_none());
        assert!(super::query_limit_note(500, 1000).is_some_and(|n| n.contains("(500)")));
    }

    use super::*;
    use nodespace_daemon::nodespace::CloseSkill;
    use nodespace_test_builders::TaskProps;

    fn compared() -> SkillComparison {
        SkillComparison {
            closest: vec![
                CloseSkill {
                    id: "skill-1".into(),
                    name: "Invoice Reminders".into(),
                    similarity: 0.91234,
                    use_for: "Remind a client of an unpaid invoice".into(),
                    not_for: Some("Write a new invoice".into()),
                },
                CloseSkill {
                    id: "skill-2".into(),
                    name: "Garden\u{1b}[31m Planting".into(),
                    similarity: 0.5,
                    use_for: "Plan the garden".into(),
                    not_for: None,
                },
            ],
            unavailable: None,
        }
    }

    #[test]
    fn a_comparison_prints_each_close_skill_with_its_score_and_texts() {
        assert_eq!(
            skill_comparison_lines(&compared()),
            [
                "closest skills (same role, most similar first):",
                "  0.912  Invoice Reminders (skill-1)",
                "         use_for: Remind a client of an unpaid invoice",
                "         not_for: Write a new invoice",
                "  0.500  Garden Planting (skill-2)",
                "         use_for: Plan the garden",
            ]
        );
    }

    #[test]
    fn a_comparison_that_could_not_run_says_why() {
        let comparison = SkillComparison {
            closest: Vec::new(),
            unavailable: Some("the embedding model is not loaded".into()),
        };
        assert_eq!(
            skill_comparison_lines(&comparison),
            ["closest skills:  not compared: the embedding model is not loaded"]
        );
        assert_eq!(
            skill_comparison_json(&comparison),
            json!({ "closest": [], "unavailable": "the embedding model is not loaded" })
        );
        assert_eq!(
            skill_comparison_lines(&SkillComparison::default()),
            ["closest skills:  no other skill to compare"]
        );
    }

    #[test]
    fn a_comparison_in_json_carries_every_field() {
        assert_eq!(
            skill_comparison_json(&compared())["closest"][0],
            json!({
                "id": "skill-1",
                "name": "Invoice Reminders",
                "similarity": 0.91234,
                "use_for": "Remind a client of an unpaid invoice",
                "not_for": "Write a new invoice",
            })
        );
        assert_eq!(
            skill_comparison_json(&compared())["closest"][1]["not_for"],
            Value::Null
        );
    }

    fn batch_comparisons() -> Vec<BatchSkillComparison> {
        vec![
            BatchSkillComparison {
                node_id: "skill-9".into(),
                comparison: Some(compared()),
            },
            BatchSkillComparison {
                node_id: "skill-\u{1b}[31m8".into(),
                comparison: Some(SkillComparison {
                    closest: Vec::new(),
                    unavailable: Some("the embedding model is not loaded".into()),
                }),
            },
        ]
    }

    #[test]
    fn a_batch_prints_each_skills_comparison_under_its_name() {
        let names = [NodeData {
            id: "skill-9".into(),
            content: "Invoice\u{1b}[31m Chasing".into(),
            ..Default::default()
        }];
        assert_eq!(
            batch_skill_comparison_lines(&batch_comparisons(), &names),
            [
                "Invoice Chasing (skill-9):",
                "  closest skills (same role, most similar first):",
                "    0.912  Invoice Reminders (skill-1)",
                "           use_for: Remind a client of an unpaid invoice",
                "           not_for: Write a new invoice",
                "    0.500  Garden Planting (skill-2)",
                "           use_for: Plan the garden",
                "skill-8:",
                "  closest skills:  not compared: the embedding model is not loaded",
            ]
        );
        assert!(batch_skill_comparison_lines(&[], &names).is_empty());
    }

    #[test]
    fn a_batch_in_json_carries_each_skills_id_and_comparison() {
        let value = batch_skill_comparisons_json(&batch_comparisons());
        assert_eq!(value[0]["node_id"], "skill-9");
        assert_eq!(
            value[0]["skill_comparison"],
            skill_comparison_json(&compared())
        );
        assert_eq!(
            value[1]["skill_comparison"],
            json!({ "closest": [], "unavailable": "the embedding model is not loaded" })
        );
    }

    fn dry_run(allowed: bool, unresolved: bool) -> DryRunUpdateResponse {
        DryRunUpdateResponse {
            node_id: "task-1".into(),
            version: 4,
            allowed,
            play_id: if allowed {
                String::new()
            } else {
                "play-9".into()
            },
            rule_name: if allowed {
                String::new()
            } else {
                "reject-starting-a-blocked-task".into()
            },
            message: if allowed {
                String::new()
            } else {
                "finish the blocker first".into()
            },
            unresolved,
        }
    }

    /// A dry run says which way it went, names the rule and its message on a
    /// rejection, and always says nothing was written.
    #[test]
    fn a_dry_run_is_printed_as_allowed_or_with_the_rule_that_rejects() {
        let allowed = dry_run(true, false);
        assert_eq!(
            dry_run_json(&allowed),
            json!({ "dry_run": true, "node_id": "task-1", "version": 4, "allowed": true })
        );
        let text = dry_run_text(&allowed);
        assert!(text.starts_with("Dry run: allowed."), "{text}");
        assert!(text.ends_with("Nothing was written."), "{text}");

        let rejected = dry_run(false, false);
        assert_eq!(
            dry_run_json(&rejected),
            json!({
                "dry_run": true, "node_id": "task-1", "version": 4, "allowed": false,
                "rejected_by": {
                    "play_id": "play-9",
                    "rule_name": "reject-starting-a-blocked-task",
                    "message": "finish the blocker first"
                }
            })
        );
        let text = dry_run_text(&rejected);
        for part in [
            "Dry run: rejected.",
            "'reject-starting-a-blocked-task'",
            "play play-9",
            "finish the blocker first",
            "Nothing was written.",
        ] {
            assert!(text.contains(part), "missing {part:?}: {text}");
        }

        let unresolved = dry_run(false, true);
        let value = dry_run_json(&unresolved);
        assert_eq!(value["allowed"], false);
        assert_eq!(value["unresolved"]["reason"], "finish the blocker first");
        assert!(value.get("rejected_by").is_none());
        assert!(dry_run_text(&unresolved).contains("could not be evaluated"));
    }

    fn sample_node() -> NodeData {
        NodeData {
            id: "abc-123".into(),
            node_type: "text".into(),
            content: "hello".into(),
            properties: r#"{"foo":"bar","n":42}"#.into(),
            version: 7,
            lifecycle_status: "active".into(),
            created_at: "2026-05-17T12:00:00Z".into(),
            modified_at: "2026-05-17T12:00:01Z".into(),
            markdown: String::new(),
            title: None,
        }
    }

    fn comment_node(id: &str, node_type: &str, content: &str, created_at: &str) -> NodeData {
        NodeData {
            id: id.into(),
            node_type: node_type.into(),
            content: content.into(),
            properties: "{}".into(),
            created_at: created_at.into(),
            ..sample_node()
        }
    }

    fn sample_threads() -> Vec<CommentThreadData> {
        vec![
            CommentThreadData {
                comment: Some(comment_node(
                    "c1",
                    "comment",
                    "Whole node\nsecond line",
                    "2026-12-06T10:00:00Z",
                )),
                range: None,
                highlight: None,
                highlight_lost: false,
                replies: vec![comment_node(
                    "r1",
                    "comment",
                    "Agreed",
                    "2026-12-06T10:05:00Z",
                )],
                authors: [
                    ("c1".to_string(), person("p1", "Ada")),
                    ("r1".to_string(), person("p2", "Grace")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            CommentThreadData {
                comment: Some(comment_node(
                    "c2",
                    "comment",
                    "On a word",
                    "2026-12-06T11:00:00Z",
                )),
                range: Some(quote_range(4, 9, "quick")),
                highlight: Some(quote_range(13, 18, "quick")),
                ..Default::default()
            },
            CommentThreadData {
                comment: Some(comment_node(
                    "c3",
                    "comment",
                    "On a gone word",
                    "2026-12-06T12:00:00Z",
                )),
                range: Some(quote_range(0, 4, "slow")),
                highlight_lost: true,
                ..Default::default()
            },
        ]
    }

    fn quote_range(start: u64, end: u64, quote: &str) -> nodespace_daemon::nodespace::CommentRange {
        nodespace_daemon::nodespace::CommentRange {
            start,
            end,
            quote: quote.into(),
        }
    }

    fn person(id: &str, title: &str) -> NodeReference {
        NodeReference {
            id: id.into(),
            title: Some(title.into()),
            node_type: "person".into(),
        }
    }

    #[test]
    fn the_comment_count_reads_as_comments_and_replies() {
        let count = |comments, replies| CommentCount {
            comments,
            replies,
            lost_highlights: 0,
        };
        assert_eq!(comment_count_text(&count(0, 0)), "0 (0 replies)");
        assert_eq!(comment_count_text(&count(2, 1)), "2 (1 reply)");
        assert_eq!(comment_count_text(&count(3, 4)), "3 (4 replies)");
        assert_eq!(
            comment_count_json(&CommentCount {
                lost_highlights: 1,
                ..count(3, 4)
            }),
            json!({ "comments": 3, "replies": 4, "lost_highlights": 1 })
        );
    }

    #[test]
    fn a_read_shows_a_highlights_lost_line_only_when_one_is_lost() {
        let node = ContextNode {
            node: Some(sample_node()),
            ..Default::default()
        };
        let read = |lost_highlights| {
            let out = &mut Vec::new();
            write_read_node(
                out,
                &node,
                None,
                Some(&CommentCount {
                    comments: 2,
                    replies: 0,
                    lost_highlights,
                }),
            )
            .unwrap();
            String::from_utf8(std::mem::take(out)).unwrap()
        };
        assert!(!read(0).contains("highlights lost"));
        let lost = read(1);
        let comments_at = lost.find("comments:        2 (0 replies)\n").unwrap();
        assert_eq!(
            lost.find("highlights lost: 1\n"),
            Some(comments_at + "comments:        2 (0 replies)\n".len()),
            "{lost}"
        );
    }

    #[test]
    fn each_comment_shows_its_id_time_quote_and_text_with_its_replies_under_it() {
        let lines = comment_thread_lines(&sample_threads(), "n1", &HashMap::new());
        assert_eq!(
            lines,
            vec![
                "",
                "comment c1  2026-12-06T10:00:00Z  by Ada",
                "    Whole node",
                "    second line",
                "    reply r1  2026-12-06T10:05:00Z  by Grace",
                "        Agreed",
                "",
                "comment c2  2026-12-06T11:00:00Z",
                "    on: \"quick\"",
                "    On a word",
                "",
                "comment c3  2026-12-06T12:00:00Z",
                "    on: \"slow\"  (highlight lost: the text changed)",
                "    On a gone word",
            ]
        );
    }

    #[test]
    fn comment_text_is_stripped_of_terminal_control_sequences() {
        let threads = vec![CommentThreadData {
            comment: Some(comment_node(
                "c1",
                "comment",
                "\u{1b}[2Jcleared",
                "2026-12-06T10:00:00Z",
            )),
            range: None,
            highlight: None,
            highlight_lost: false,
            replies: Vec::new(),
            authors: [("c1".to_string(), person("p1", "\u{1b}[2JAda"))]
                .into_iter()
                .collect(),
            ..Default::default()
        }];
        let lines = comment_thread_lines(&threads, "n1", &HashMap::new());
        assert!(lines.iter().all(|line| !line.contains('\u{1b}')));
    }

    #[test]
    fn a_comment_on_a_node_under_the_one_read_names_that_node() {
        let on = |id: &str, target: &str| CommentThreadData {
            comment: Some(comment_node(id, "comment", "text", "2026-12-06T10:00:00Z")),
            target_id: target.to_string(),
            ..Default::default()
        };
        let long = format!("- [ ] {}\nsecond line", "x".repeat(100));
        let labels: HashMap<&str, &str> = [
            ("box", "- [ ] Evidence here\nsecond line"),
            ("long", long.as_str()),
            ("evil", "\u{1b}[2Jcleared"),
        ]
        .into_iter()
        .collect();
        let lines = comment_thread_lines(
            &[
                on("c1", "n1"),
                on("c2", "box"),
                on("c3", "deeper"),
                on("c4", "long"),
                on("c5", "evil"),
            ],
            "n1",
            &labels,
        );
        let node_lines: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("    node: "))
            .collect();
        assert_eq!(
            node_lines,
            vec![
                // Nothing for c1: it is on the node read.
                "    node: - [ ] Evidence here  (box)",
                // Beyond what the read returned: its id alone.
                "    node: deeper",
                &format!("    node: - [ ] {}…  (long)", "x".repeat(74)),
                "    node: cleared  (evil)",
            ]
        );
        assert!(lines.iter().all(|line| !line.contains('\u{1b}')));
    }

    #[test]
    fn the_body_labels_reach_every_level_of_the_body() {
        let node = |id: &str, children: Vec<BodyNode>| BodyNode {
            node: Some(comment_node(id, "text", &format!("text of {id}"), "t")),
            children,
        };
        let body = NodeBody {
            children: vec![node("heading", vec![node("box", Vec::new())])],
            ..Default::default()
        };
        let labels = body_labels(Some(&body));
        assert_eq!(labels.get("heading"), Some(&"text of heading"));
        assert_eq!(labels.get("box"), Some(&"text of box"));
        assert!(body_labels(None).is_empty());
    }

    #[test]
    fn the_comments_json_names_the_node_each_comment_is_on() {
        let threads = vec![CommentThreadData {
            comment: Some(comment_node("c1", "comment", "text", "t")),
            target_id: "box".to_string(),
            ..Default::default()
        }];
        assert_eq!(comment_threads_json(&threads)[0]["node_id"], "box");
        assert_eq!(
            comment_threads_json(&sample_threads())[0]["node_id"],
            Value::Null
        );
    }

    #[test]
    fn the_comments_json_carries_each_comment_with_its_range_and_replies() {
        let value = comment_threads_json(&sample_threads());
        assert_eq!(value[0]["id"], "c1");
        assert_eq!(value[0]["content"], "Whole node\nsecond line");
        assert_eq!(value[0]["created_at"], "2026-12-06T10:00:00Z");
        assert_eq!(value[0]["range"], Value::Null);
        assert_eq!(value[0]["author"], json!({ "id": "p1", "title": "Ada" }));
        assert_eq!(value[0]["replies"][0]["id"], "r1");
        assert_eq!(
            value[0]["replies"][0]["author"],
            json!({ "id": "p2", "title": "Grace" })
        );
        assert_eq!(value[1]["author"], Value::Null);
        assert_eq!(value[0]["replies"][0]["content"], "Agreed");
        assert_eq!(
            value[1]["range"],
            json!({ "start": 4, "end": 9, "quote": "quick" })
        );
        assert_eq!(
            value[1]["highlight"],
            json!({ "start": 13, "end": 18, "quote": "quick" })
        );
        assert_eq!(value[1]["highlight_lost"], false);
        assert_eq!(value[1]["replies"], json!([]));
        assert_eq!(value[0]["highlight"], Value::Null);
        assert_eq!(value[0]["highlight_lost"], false);
        assert_eq!(value[2]["highlight"], Value::Null);
        assert_eq!(value[2]["highlight_lost"], true);
    }

    #[test]
    fn node_to_json_inlines_properties_as_nested_object() {
        let json = node_to_json(&sample_node());
        // Scripts pipe `nodespace node batch-get --id ID --json | jq '.nodes[0].properties.foo'`;
        // if this regresses to a JSON-encoded string they'd need a double
        // decode. Lock the inlined shape in.
        assert_eq!(json["properties"]["foo"], "bar");
        assert_eq!(json["properties"]["n"], 42);
        assert_eq!(json["id"], "abc-123");
        assert_eq!(json["version"], 7);
    }

    /// `NodeData.title` must reach `nodespace node batch-get --json` /
    /// `nodespace query --json` output, not be silently dropped the way it
    /// was when `NodeData` carried no `title` field at all.
    #[test]
    fn node_to_json_includes_title_when_present() {
        let node = NodeData {
            title: Some("Michael Libio".into()),
            ..sample_node()
        };

        let json = node_to_json(&node);

        assert_eq!(json["title"], "Michael Libio");
    }

    /// Absence (this node type never gets a title) omits the key entirely —
    /// matching `nodespace_types::Node`'s own `skip_serializing_if =
    /// "Option::is_none"`, so a consumer scripting against either the CLI's
    /// JSON or the Tauri app's JSON sees the same presence rule.
    #[test]
    fn node_to_json_omits_title_when_absent() {
        let json = node_to_json(&sample_node());

        assert!(json.get("title").is_none());
    }

    /// A present-but-empty title (title_template fields all still blank) is a
    /// real, distinct value from absence and must not be collapsed into it.
    #[test]
    fn node_to_json_includes_an_empty_title_when_present_but_blank() {
        let node = NodeData {
            title: Some(String::new()),
            ..sample_node()
        };

        let json = node_to_json(&node);

        assert_eq!(json["title"], "");
    }

    #[test]
    fn node_to_json_falls_back_to_raw_string_for_malformed_properties() {
        let mut node = sample_node();
        node.properties = "{not valid json".into();
        let json = node_to_json(&node);
        // Unreachable in practice (daemon always serializes via serde), but
        // we degrade rather than panic if that contract ever breaks.
        assert_eq!(json["properties"], "{not valid json");
    }

    /// The exact shape a clean install returns for `query --type task --json`.
    /// A consumer reading `.properties.status` got `None` and could conclude
    /// "status unknown" about real data — the bug this flattening prevents.
    #[test]
    fn node_to_json_flattens_namespaced_properties_to_bare_field_names() {
        let mut node = sample_node();
        node.node_type = "task".into();
        node.properties = r#"{"task":{"_schema_version":1,"status":"open"}}"#.into();

        let json = node_to_json(&node);

        assert_eq!(json["properties"]["status"], "open");
        // The schema id must not be observable anywhere on the CLI surface.
        assert!(!TaskProps::in_properties(&json["properties"]).exists());
    }

    /// `_`-prefixed keys are internal in the fallback branch too, where the
    /// properties carry no namespace for this node's type.
    #[test]
    fn node_to_json_hides_underscore_prefixed_internals_when_already_flat() {
        let mut node = sample_node();
        node.node_type = "text".into();
        node.properties = r#"{"_schema_version":1,"_seed":{"v":"x"},"note":"keep"}"#.into();

        let json = node_to_json(&node);

        assert_eq!(json["properties"]["note"], "keep");
        assert!(json["properties"].get("_schema_version").is_none());
        assert!(json["properties"].get("_seed").is_none());
    }

    /// Sibling namespaces (e.g. a seeded node's `_seed`) coexist with the type
    /// namespace at rest. Only the type's own fields are exposed.
    #[test]
    fn node_to_json_exposes_only_the_matching_type_namespace() {
        let mut node = sample_node();
        node.node_type = "skill".into();
        node.properties =
            r#"{"_seed":{"version":"abc"},"skill":{"use_for":"d","version":"1.0"}}"#.into();

        let json = node_to_json(&node);

        // `skill.version` wins; the `_seed` namespace never surfaces, so the
        // two `version` keys cannot collide in the flat output.
        assert_eq!(json["properties"]["version"], "1.0");
        assert_eq!(json["properties"]["use_for"], "d");
        assert!(json["properties"].get("_seed").is_none());
    }

    /// A user-defined type flattens by the same rule as a core type.
    #[test]
    fn node_to_json_flattens_user_defined_types() {
        let mut node = sample_node();
        node.node_type = "venue".into();
        node.properties = r#"{"venue":{"capacity":250,"_schema_version":2}}"#.into();

        let json = node_to_json(&node);

        assert_eq!(json["properties"]["capacity"], 250);
        assert!(json["properties"].get("venue").is_none());
        assert!(json["properties"].get("_schema_version").is_none());
    }

    /// A dormant namespace left by a previous type change is not exposed.
    #[test]
    fn node_to_json_hides_dormant_namespaces() {
        let mut node = sample_node();
        node.node_type = "task".into();
        node.properties = r#"{"task":{"status":"done"},"text":{"stale":"old"}}"#.into();

        let json = node_to_json(&node);

        assert_eq!(json["properties"]["status"], "done");
        assert!(json["properties"].get("text").is_none());
        assert!(json["properties"].get("stale").is_none());
    }

    /// Properties that are already flat (no namespace for this type) pass
    /// through, so untyped nodes keep working.
    #[test]
    fn node_to_json_passes_through_already_flat_properties() {
        let json = node_to_json(&sample_node());
        assert_eq!(json["properties"]["foo"], "bar");
        assert_eq!(json["properties"]["n"], 42);
    }

    /// An object-valued schema field inside the type namespace is a real value,
    /// not a namespace, and must survive flattening intact. Only siblings of the
    /// type namespace are filtered, and only in the already-flat fallback.
    #[test]
    fn node_to_json_preserves_object_valued_fields_inside_the_namespace() {
        let mut node = sample_node();
        node.node_type = "invoice".into();
        node.properties = r#"{"invoice":{"billing":{"city":"Berlin"},"amount":42}}"#.into();

        let json = node_to_json(&node);

        assert_eq!(json["properties"]["billing"]["city"], "Berlin");
        assert_eq!(json["properties"]["amount"], 42);
    }

    /// `relationship get`'s nodes arrive in the frontend's typed shape. They
    /// must come out matching every other command's, or a consumer would have
    /// to know which command it called before it could read `node_type`.
    #[test]
    fn related_node_is_rekeyed_to_the_cli_node_shape() {
        let typed = serde_json::json!({
            "id": "n1",
            "nodeType": "ticket",
            "content": "target",
            "title": "A ticket",
            "properties": {"severity": "high"},
            "version": 2,
            "createdAt": "2026-05-17T12:00:00Z",
            "modifiedAt": "2026-05-17T12:00:01Z",
            "uri": "nodespace://n1",
        });

        let out = related_node_to_json(&typed);

        assert_eq!(out["node_type"], "ticket");
        assert_eq!(out["created_at"], "2026-05-17T12:00:00Z");
        assert_eq!(out["modified_at"], "2026-05-17T12:00:01Z");
        assert_eq!(out["properties"]["severity"], "high");
        // camelCase spellings and the injected `uri` are not part of the CLI shape.
        assert!(out.get("nodeType").is_none());
        assert!(out.get("createdAt").is_none());
        assert!(out.get("uri").is_none());
    }

    /// Promoted typed fields belong under `properties`, not beside it — one
    /// shape, and the stored value wins over the promoted copy.
    #[test]
    fn related_node_folds_promoted_typed_fields_into_properties() {
        let typed = serde_json::json!({
            "id": "t1",
            "nodeType": "task",
            "content": "Buy groceries",
            "properties": {"status": "open"},
            "status": "open",
            "priority": "high",
            "uri": "nodespace://t1",
        });

        let out = related_node_to_json(&typed);

        assert_eq!(out["properties"]["status"], "open");
        assert_eq!(out["properties"]["priority"], "high");
        assert!(out.get("status").is_none());
        assert!(out.get("priority").is_none());
    }

    /// A core type's promoted fields come back under their storage keys — the
    /// spelling every other CLI command emits and `--property` writes — not
    /// the camelCase wire key the typed conversion moved them to.
    #[test]
    fn related_node_restores_promoted_fields_under_storage_keys() {
        let typed = serde_json::json!({
            "id": "p1",
            "nodeType": "person",
            "content": "",
            "properties": {"team": "Core"},
            "firstName": "Ada",
            "email": "ada@example.com",
        });

        let out = related_node_to_json(&typed);

        assert_eq!(
            out["properties"],
            serde_json::json!({
                "first_name": "Ada",
                "email": "ada@example.com",
                "team": "Core"
            })
        );
        assert!(out["properties"].get("firstName").is_none());
        assert!(out.get("firstName").is_none());
    }

    /// `task_node_to_value` defaults an absent `status` to "open" via
    /// `unwrap_or_default()` — it is not an `Option`, so unlike the other
    /// promoted fields it is serialized even when nothing was stored. Dropping
    /// promoted keys outright therefore lost it, and `relationship get`
    /// reported no status where `node get` reported "open".
    #[test]
    fn related_node_keeps_a_synthesized_status_absent_from_properties() {
        let typed = serde_json::json!({
            "id": "t1",
            "nodeType": "task",
            "content": "Buy groceries",
            "properties": {"priority": "high"},
            "status": "open",
            "uri": "nodespace://t1",
        });

        let out = related_node_to_json(&typed);

        assert_eq!(
            out["properties"]["status"], "open",
            "a promoted field `properties` does not carry must not be lost"
        );
        assert_eq!(out["properties"]["priority"], "high");
    }

    /// A node with inbound mentions carries `mentionedIn`; every key in the
    /// CLI's shape is snake_case, so it must not survive as camelCase.
    #[test]
    fn related_node_rekeys_mentioned_in() {
        let typed = serde_json::json!({
            "id": "n1",
            "nodeType": "text",
            "content": "hello",
            "properties": {},
            "mentions": ["other"],
            "mentionedIn": [{"id": "src", "nodeType": "text"}],
        });

        let out = related_node_to_json(&typed);

        assert!(out.get("mentioned_in").is_some());
        assert!(out.get("mentionedIn").is_none());
        assert!(out.get("mentions").is_some());
        // Neither is a promoted property.
        assert!(out["properties"].get("mentioned_in").is_none());
    }

    /// A schema reached through a relationship is a node like any other: it
    /// is re-keyed to the CLI's node shape, with its stored definition under
    /// `properties`. The typed schema is read with `schema get`.
    #[test]
    fn related_schema_node_is_rekeyed_like_any_node() {
        let schema = serde_json::json!({
            "id": "invoice",
            "nodeType": "schema",
            "content": "Invoice",
            "properties": {"isCore": false, "schemaVersion": 1, "fields": []},
            "createdAt": "2026-05-17T12:00:00Z",
        });

        let out = related_node_to_json(&schema);

        assert_eq!(out["node_type"], "schema");
        assert_eq!(out["created_at"], "2026-05-17T12:00:00Z");
        assert_eq!(out["properties"]["schemaVersion"], 1);
        assert!(out.get("nodeType").is_none());
    }

    /// `fields` is not a reserved property name: a user-defined type may
    /// declare one, and it is re-keyed like any other node.
    #[test]
    fn related_node_rekeys_a_user_type_that_has_a_fields_property() {
        let typed = serde_json::json!({
            "id": "f1",
            "nodeType": "form",
            "content": "Signup form",
            "properties": {"fields": ["name", "email"]},
            "createdAt": "2026-05-17T12:00:00Z",
        });

        let out = related_node_to_json(&typed);

        assert_eq!(out["node_type"], "form");
        assert_eq!(out["created_at"], "2026-05-17T12:00:00Z");
        assert_eq!(out["properties"]["fields"][0], "name");
    }

    /// A node whose only properties are internal renders as empty, not as a
    /// leaked namespace — and human mode omits the line entirely.
    #[test]
    fn flatten_yields_empty_object_when_only_internals_present() {
        let flat = properties_to_json(&NodeData {
            node_type: "task".into(),
            properties: r#"{"task":{"_schema_version":1}}"#.into(),
            ..sample_node()
        });
        assert_eq!(flat, serde_json::json!({}));
    }

    fn previewed() -> DeleteNodeResponse {
        DeleteNodeResponse {
            node_id: "abc123".into(),
            existed: true,
            deleted_count: 0,
            title: "Q3 planning".into(),
            node_type: "text".into(),
            version: 7,
            descendant_count: 4,
        }
    }

    const HOSTILE: &str = "safe\u{1B}[8m hidden\u{1B}[2K\u{07}\u{1B}[0m";

    #[test]
    fn delete_result_and_preview_strip_terminal_controls_from_graph_text() {
        let mut response = previewed();
        response.title = format!("Q3 {HOSTILE}");
        response.node_id = format!("id{HOSTILE}");
        response.node_type = format!("ty{HOSTILE}");
        response.deleted_count = 5;

        let result = delete_result_line(&response);
        let preview = delete_preview_headline(&response);
        for line in [&result, &preview] {
            assert!(
                !line.contains('\u{1B}') && !line.contains('\u{07}'),
                "{line:?}"
            );
        }
        assert_eq!(
            result,
            "Deleted \"Q3 safe hidden\" (idsafe hidden) and 4 nested nodes"
        );
        assert_eq!(
            preview,
            "Would delete \"Q3 safe hidden\" (idsafe hidden, tysafe hidden v7) and 4 nested nodes."
        );

        response.existed = false;
        assert!(!delete_result_line(&response).contains('\u{1B}'));
    }

    #[test]
    fn human_schema_strips_terminal_controls_from_name_and_templates() {
        let mut schema = SchemaNode::new("note", format!("Note{HOSTILE}"));
        schema.title_template = Some(format!("{{title}}{HOSTILE}"));
        schema.properties_header_summary_template = Some(format!("{{x}}{HOSTILE}"));
        schema.extends = Some(format!("base{HOSTILE}"));

        let text = format_human_schema(&schema);
        assert!(
            !text.contains('\u{1B}') && !text.contains('\u{07}'),
            "{text:?}"
        );
        assert!(text.contains("name:            Notesafe hidden\n"));
        assert!(text.contains("title_template:  {title}safe hidden\n"));
        assert!(text.contains("summary_template: {x}safe hidden\n"));
        assert!(text.contains("extends:         basesafe hidden\n"));
    }

    #[test]
    fn delete_preview_json_is_the_shape_agents_parse() {
        let command = delete_confirm_command(&previewed(), &[]);
        assert_eq!(
            delete_preview_json(&previewed(), &command),
            serde_json::json!({
                "node_id": "abc123",
                "existed": true,
                "deleted": false,
                "title": "Q3 planning",
                "node_type": "text",
                "version": 7,
                "descendant_count": 4,
                "confirm_command": "nodespace node delete abc123 --version 7 --descendants 4",
            })
        );
    }

    #[test]
    fn delete_confirm_command_keeps_the_database_it_previewed() {
        let routing = [
            "--socket".to_string(),
            "/tmp/my dir/ns.sock".to_string(),
            "--database".to_string(),
            "work".to_string(),
        ];
        assert_eq!(
            delete_confirm_command(&previewed(), &routing),
            "nodespace --socket '/tmp/my dir/ns.sock' --database work \
             node delete abc123 --version 7 --descendants 4"
        );
    }

    fn sample_schema_json() -> String {
        serde_json::json!({
            "id": "invoice",
            "nodeType": "schema",
            "content": "Invoice",
            "version": 3,
            "createdAt": "2026-05-17T12:00:00Z",
            "modifiedAt": "2026-05-18T12:00:00Z",
            "properties": {},
            "lifecycleStatus": "active",
            "isCore": false,
            "abstract": true,
            "extends": "document",
            "children": { "rule": "none" },
            "schemaVersion": 2,
            "fields": [{ "name": "amount", "type": "number", "friendlyName": "Amount" }],
            "relationships": [{
                "name": "billed_to",
                "targetType": "customer",
                "direction": "out",
                "cardinality": "one",
                "reverseName": "invoices",
                "reverseCardinality": "many"
            }],
            "titleTemplate": "{amount}",
            "propertiesHeaderSummaryTemplate": "{amount}"
        })
        .to_string()
    }

    /// `schema get` reads a schema under the keys `schema create` and
    /// `schema update` write it with: `title_template` is one top-level key
    /// on both sides, and nothing is nested under `properties`.
    #[test]
    fn schema_json_uses_the_keys_the_schema_params_take() {
        let schema = parse_schema(&sample_schema_json()).unwrap();
        let out = schema_to_json(&schema);

        assert_eq!(out["id"], "invoice");
        assert_eq!(out["node_type"], "schema");
        assert_eq!(out["content"], "Invoice");
        assert_eq!(out["version"], 3);
        assert_eq!(out["is_core"], false);
        assert_eq!(out["schema_version"], 2);
        assert_eq!(out["abstract"], true);
        assert_eq!(out["extends"], "document");
        assert_eq!(out["children"], serde_json::json!({ "rule": "none" }));
        assert_eq!(out["title_template"], "{amount}");
        assert_eq!(out["properties_header_summary_template"], "{amount}");
        assert_eq!(out["fields"][0]["friendlyName"], "Amount");
        assert_eq!(out["relationships"][0]["reverseName"], "invoices");

        for absent in [
            "properties",
            "titleTemplate",
            "isCore",
            "nodeType",
            "parent",
        ] {
            assert!(out.get(absent).is_none(), "`{absent}` must not appear");
        }

        // Every create parameter a schema carries is read back under the
        // same name.
        let params: nodespace_types::CreateSchemaParams =
            serde_json::from_value(serde_json::json!({
                "name": out["content"],
                "fields": out["fields"],
                "relationships": out["relationships"],
                "extends": out["extends"],
                "abstract": out["abstract"],
                "children": out["children"],
                "title_template": out["title_template"],
                "properties_header_summary_template": out["properties_header_summary_template"],
            }))
            .expect("the read shape feeds the create parameters");
        assert_eq!(params.title_template.as_deref(), Some("{amount}"));
    }

    #[test]
    fn schema_json_omits_what_a_schema_does_not_declare() {
        let schema = SchemaNode::new("note", "Note");
        let out = schema_to_json(&schema);

        for absent in [
            "abstract",
            "extends",
            "children",
            "parent",
            "title_template",
            "properties_header_summary_template",
        ] {
            assert!(out.get(absent).is_none(), "`{absent}` must not appear");
        }
        assert_eq!(out["fields"], serde_json::json!([]));
        assert_eq!(out["relationships"], serde_json::json!([]));
    }

    /// A built-in type's `custom_fields` are read apart from its `fields`, in the
    /// JSON and in the human layout, and are left out when there are none.
    #[test]
    fn a_schema_read_lists_custom_fields_apart_from_fields_and_omits_them_when_empty() {
        let field = |name: &str| nodespace_core::models::SchemaField {
            name: name.to_string(),
            friendly_name: name.to_string(),
            field_type: nodespace_core::models::SchemaFieldType::Number,
            ..Default::default()
        };
        let mut schema = SchemaNode::new("task", "Task");
        schema.fields = vec![field("priority")];
        let bare = schema_to_json(&schema);
        assert!(bare.get("custom_fields").is_none(), "{bare}");
        assert!(!format_human_schema(&schema).contains("custom_fields"));

        schema.custom_fields = vec![field("effort")];
        let out = schema_to_json(&schema);
        assert_eq!(out["fields"][0]["name"], "priority");
        assert_eq!(out["custom_fields"].as_array().unwrap().len(), 1);
        assert_eq!(out["custom_fields"][0]["name"], "effort");
        let text = format_human_schema(&schema);
        let (shipped, added) = text
            .split_once("custom_fields:")
            .expect("a custom_fields section");
        assert!(
            shipped.contains("priority: number") && !shipped.contains("effort"),
            "{text}"
        );
        assert!(added.contains("effort: number"), "{text}");
    }

    #[test]
    fn a_malformed_schema_is_an_error_not_an_empty_one() {
        assert!(parse_schema("{\"id\": 1}").is_err());
    }

    /// `schema create` names the schema's own values as `schema get` does, so
    /// one set of keys reads both.
    #[test]
    fn a_created_schema_prints_under_the_keys_a_schema_read_uses() {
        let created: CreateSchemaOutput = serde_json::from_value(serde_json::json!({
            "schemaId": "invoice",
            "isCore": false,
            "version": 1,
            "description": "A bill",
            "fields": [{ "name": "amount", "type": "number" }],
            "extends": "document",
            "warnings": ["field 'status' shadows a core property"],
        }))
        .expect("the daemon's create result");

        let value = schema_created_to_json(&created);
        assert_eq!(value["id"], "invoice");
        assert_eq!(value["is_core"], false);
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["description"], "A bill");
        assert_eq!(value["fields"][0]["name"], "amount");
        assert_eq!(value["relationships"], serde_json::json!([]));
        assert_eq!(value["extends"], "document");
        assert_eq!(
            value["warnings"][0],
            "field 'status' shadows a core property"
        );
        for wire_key in ["schemaId", "isCore", "version"] {
            assert!(value.get(wire_key).is_none(), "{wire_key} leaked");
        }
    }

    /// Both schema writes print JSON only when asked: the flag picks between
    /// the snake_case object and the summary.
    #[test]
    fn schema_writes_print_json_only_with_the_json_flag() {
        let created = r#"{"schemaId":"invoice","isCore":false,"version":1,"description":"A bill","fields":[]}"#;
        let as_json: Value =
            serde_json::from_str(&render_schema_created(created, true).expect("json"))
                .expect("--json prints JSON");
        assert_eq!(as_json["id"], "invoice");
        assert_eq!(
            render_schema_created(created, false).expect("summary"),
            "Created schema invoice\nfields:\n    (none)"
        );

        let updated = r#"{"schemaId":"invoice","success":true,"fieldsAdded":2}"#;
        let as_json: Value =
            serde_json::from_str(&render_schema_updated(updated, true).expect("json"))
                .expect("--json prints JSON");
        assert_eq!(as_json["fields_added"], 2);
        assert_eq!(
            render_schema_updated(updated, false).expect("summary"),
            "Updated schema invoice\n    fields added: 2"
        );
    }

    #[test]
    fn an_updated_schema_reports_only_the_changes_it_made() {
        let updated: SchemaUpdateOutput = serde_json::from_value(serde_json::json!({
            "schemaId": "invoice",
            "success": true,
            "fieldsAdded": 2,
            "fieldValuesAdded": 1,
        }))
        .expect("the daemon's update result");

        assert_eq!(
            schema_updated_to_json(&updated),
            serde_json::json!({
                "id": "invoice",
                "success": true,
                "fields_added": 2,
                "field_values_added": 1,
            })
        );
    }

    fn assert_clean(text: &str) {
        assert!(
            !text.contains('\u{1B}') && !text.contains('\u{07}'),
            "terminal control leaked: {text:?}"
        );
    }

    #[test]
    fn human_schema_strips_controls_from_every_graph_field() {
        let mut value: serde_json::Value = serde_json::from_str(&sample_schema_json()).unwrap();
        value["id"] = format!("invoice{HOSTILE}").into();
        value["relationships"][0]["name"] = format!("billed{HOSTILE}").into();
        value["relationships"][0]["targetType"] = format!("cust{HOSTILE}").into();
        value["relationships"][0]["reverseName"] = format!("inv{HOSTILE}").into();
        value["contextPaths"] = serde_json::json!([[format!("path{HOSTILE}")]]);
        let schema: SchemaNode = serde_json::from_value(value).unwrap();

        let text = format_human_schema(&schema);
        assert_clean(&text);
        assert!(text.contains("id:              invoicesafe hidden\n"));
        assert!(text.contains("billedsafe hidden -> custsafe hidden (reverse: invsafe hidden)"));
        assert!(text.contains("pathsafe hidden"));
    }

    #[test]
    fn schema_write_summaries_strip_controls_from_graph_fields() {
        let created = serde_json::json!({
            "schemaId": format!("invoice{HOSTILE}"),
            "isCore": false,
            "version": 1,
            "description": "d",
            "fields": [{ "name": "amount", "type": "number" }],
            "extends": format!("doc{HOSTILE}"),
            "relationships": [{
                "name": format!("billed{HOSTILE}"),
                "targetType": format!("cust{HOSTILE}"),
                "direction": "out",
                "cardinality": "one",
                "reverseName": format!("inv{HOSTILE}"),
                "reverseCardinality": "many"
            }],
            "warnings": [format!("careful{HOSTILE}")],
        })
        .to_string();
        let text = render_schema_created(&created, false).unwrap();
        assert_clean(&text);
        assert!(text.contains("Created schema invoicesafe hidden"));
        assert!(text.contains("warning: carefulsafe hidden"));

        let updated = serde_json::json!({
            "schemaId": format!("invoice{HOSTILE}"),
            "success": true,
            "affectedPlays": [format!("play{HOSTILE}")],
            "strandedContextPaths": [format!("path{HOSTILE}")],
        })
        .to_string();
        let text = render_schema_updated(&updated, false).unwrap();
        assert_clean(&text);
        assert!(text.contains("Updated schema invoicesafe hidden"));
        assert!(text.contains("affected play: playsafe hidden"));
        assert!(text.contains("remove_context_paths): pathsafe hidden"));
    }

    #[test]
    fn conflict_and_merge_human_output_strip_controls() {
        let record = ConflictRecordProto {
            id: format!("c{HOSTILE}"),
            kind: format!("k{HOSTILE}"),
            node_ids: vec![format!("a{HOSTILE}"), "b".into()],
            detail: format!("{{\"x\":\"d{HOSTILE}\"}}"),
            status: format!("s{HOSTILE}"),
            detected_at: format!("t{HOSTILE}"),
            detected_by: Some(format!("by{HOSTILE}")),
            occurrences: 2,
            last_seen_at: format!("l{HOSTILE}"),
            resolved_at: Some(format!("r{HOSTILE}")),
            resolution: Some(format!("{{\"y\":\"z{HOSTILE}\"}}")),
        };
        let text = format_human_conflict(&record);
        assert_clean(&text);
        assert!(text.contains("id:              csafe hidden\n"));
        assert!(text.contains("node_ids:        asafe hidden, b\n"));
        assert!(text.contains("detected_by:     bysafe hidden\n"));

        let merged = MergeNodesResponse {
            survivor_id: format!("s{HOSTILE}"),
            loser_id: format!("l{HOSTILE}"),
            properties_merged: 1,
            edges_repointed: 2,
            edges_dropped: 0,
        };
        let line = merge_outcome_line(&merged);
        assert_clean(&line);
        assert!(line.starts_with("Merged lsafe hidden into ssafe hidden: "));
    }

    #[test]
    fn a_preview_never_prints_a_command_for_an_id_with_control_characters() {
        for bad in [
            "a\u{1B}[8mb",
            "a\u{07}b",
            "a\u{0}b",
            "a\u{9b}b",
            "a\u{E0001}b",
            "a\u{202E}b",
            "a\nb",
            "a\tb",
        ] {
            let mut response = previewed();
            response.node_id = bad.into();
            let footer = delete_preview_footer(&response, &[]).join("\n");
            assert!(footer.contains("contains control characters"), "{bad:?}");
            assert!(!footer.contains("node delete"), "{bad:?}: {footer:?}");
            assert!(!footer.contains(bad), "{bad:?}: {footer:?}");
            assert_clean(&footer);
        }

        // A routing word with control characters is no safer.
        let footer = delete_preview_footer(&previewed(), &["--database".into(), "d\u{1B}b".into()]);
        assert!(!footer.join("\n").contains("node delete"));
        let footer = delete_preview_footer(&previewed(), &["--database".into(), "d\tb".into()]);
        assert!(!footer.join("\n").contains("node delete"));

        // A plain id prints exactly the command, as before.
        let plain = previewed();
        assert_eq!(
            delete_preview_footer(&plain, &[]),
            vec![
                "Nothing deleted. To delete exactly this:".to_string(),
                format!("  {}", delete_confirm_command(&plain, &[])),
            ]
        );
    }

    #[test]
    fn conflict_detail_and_resolution_strip_bidi_controls() {
        let record = ConflictRecordProto {
            detail: "{\"x\":\"a\u{202E}b\"}".into(),
            resolution: Some("{\"y\":\"c\u{202E}d\"}".into()),
            ..Default::default()
        };
        let text = format_human_conflict(&record);
        assert!(!text.contains('\u{202E}'), "{text:?}");
        assert!(text.contains("ab") && text.contains("cd"));
    }
}

/// Exit status when stdout's reader went away: 128 + SIGPIPE(13), what a shell
/// reports for a process killed by SIGPIPE.
pub const BROKEN_PIPE_EXIT_CODE: i32 = 141;

/// True when `message` is the panic text Rust's `print!`/`println!` raise for a
/// stdout write failure caused by a closed pipe (EPIPE).
fn is_stdout_broken_pipe(message: &str) -> bool {
    message.starts_with("failed printing to stdout:")
        && (message.contains("Broken pipe") || message.contains("The pipe is being closed"))
}

/// Exit quietly with [`BROKEN_PIPE_EXIT_CODE`] when `error` is a stdout
/// broken pipe that a command returned as `Err` (writers over an `impl Write`
/// such as `skill find`), rather than raised as a `println!` panic.
pub fn exit_if_broken_pipe(error: &anyhow::Error) {
    let broken = error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
    });
    if broken {
        std::process::exit(BROKEN_PIPE_EXIT_CODE);
    }
}

/// Make `nodespace ... | head` exit quietly when the reader closes early.
///
/// Rust ignores SIGPIPE, so a write to a closed pipe returns EPIPE and
/// `println!` panics with "failed printing to stdout: Broken pipe". Every
/// command prints through `println!`, so this one panic hook is the single
/// place that turns that case into a silent exit with
/// [`BROKEN_PIPE_EXIT_CODE`]. Any other panic, including other stdout write
/// errors, still goes to the previous hook unchanged.
pub fn install_broken_pipe_handler() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied());
        if message.is_some_and(is_stdout_broken_pipe) {
            std::process::exit(BROKEN_PIPE_EXIT_CODE);
        }
        previous(info);
    }));
}

#[cfg(test)]
mod broken_pipe_tests {
    use super::is_stdout_broken_pipe;

    #[test]
    fn recognises_only_the_stdout_broken_pipe_panic() {
        assert!(is_stdout_broken_pipe(
            "failed printing to stdout: Broken pipe (os error 32)"
        ));
        assert!(!is_stdout_broken_pipe(
            "failed printing to stdout: No space left on device (os error 28)"
        ));
        assert!(!is_stdout_broken_pipe(
            "failed printing to stderr: Broken pipe (os error 32)"
        ));
        assert!(!is_stdout_broken_pipe("something else"));
    }
}
