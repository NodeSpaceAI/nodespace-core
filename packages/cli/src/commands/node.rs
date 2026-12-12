//! `nodespace node ...` subcommands — thin gRPC wrappers around NodeService.

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use nodespace_daemon::nodespace::{
    CreateNodeRequest, DeleteNodeRequest, GetChildrenRequest, GetNodeContextRequest,
    GetNodeRequest, GetNodesBatchRequest, GetRootCommentsRequest, MoveNodeRequest,
    NewNodeRelationship, NodeData, NodeSortOrder, QueryNodesSimpleRequest, ReorderNodeRequest,
    UpdateNodeRequest, UpdateNodesBatchRequest,
};
use nodespace_types::RelationshipPath;
use serde_json::json;

use crate::journal::WriteJournal;
use crate::output::{self, ReadFormat};
use crate::NodeClient;

#[derive(Subcommand, Debug)]
pub enum NodeAction {
    /// Read a node with its body and what governs it: its children (a
    /// node's body, such as a task's sections and checklist), the nodes its
    /// type's context paths reach, the skills that apply to it, and the
    /// version of the read.
    Get(GetArgs),
    /// Create a new node.
    Create(CreateArgs),
    /// Update an existing node's content and/or properties.
    Update(UpdateArgs),
    /// Replace one piece of text in a node's content, leaving the rest as it
    /// is. The text to replace must appear exactly once, or nothing is
    /// written.
    Edit(EditArgs),
    /// Set a task node's status (dedicated verb — do not use `update` for this).
    #[command(name = "set-status")]
    SetStatus(SetStatusArgs),
    /// Move a node under another parent (or to the root), or change its
    /// position among its siblings. The node keeps its ID and everything
    /// nested under it.
    Move(MoveArgs),
    /// Delete a node and everything nested under it, in two steps: without
    /// `--version`/`--descendants` it only previews what would be removed and
    /// prints the exact command that deletes it.
    Delete(DeleteArgs),
    /// List the direct children of a node.
    Children(ChildrenArgs),
    /// Query nodes with structured filters.
    Query(QueryArgs),
    /// Fetch multiple nodes in one request.
    #[command(name = "batch-get")]
    BatchGet(BatchGetArgs),
    /// Update multiple nodes in one request (OCC-aware).
    #[command(name = "batch-update")]
    BatchUpdate(BatchUpdateArgs),
}

#[derive(Args, Debug)]
pub struct GetArgs {
    /// Node ID (UUID), or a prefix of it at least 8 characters long that
    /// only one node's id starts with.
    pub id: String,
    #[command(flatten)]
    pub read: ReadArgs,
    /// Also show every comment on the node and on every node under it, such
    /// as a checkbox's evidence, each with its author, its quote, whether its
    /// highlight is lost and its replies: first those on the node, then
    /// those on each node under it in outline order, each of these naming
    /// the node it is on (in JSON, `node_id` on every comment). Without it
    /// only the number of comments and replies on the node itself is shown,
    /// and of lost highlights when there are any.
    #[arg(long, conflicts_with = "version_only")]
    pub comments: bool,
}

/// How a node is read: by `node get`, and for each item by
/// `query run --with-context`.
#[derive(Args, Debug, Default)]
pub struct ReadArgs {
    /// How many levels of the node's children to return: 1 is its direct
    /// children. Default 10, at most 50. A body deeper than this is cut, and
    /// the output says so.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=50), conflicts_with = "no_children")]
    pub depth: Option<u32>,
    /// Leave the node's children out: the node, its context paths and its
    /// skills alone.
    #[arg(long = "no-children")]
    pub no_children: bool,
    /// The form to print: `markdown` (the default; the body as markdown with
    /// each node's id and version in an HTML comment above it) or `json`
    /// (the body as nested nodes under `children`).
    #[arg(long, value_enum)]
    pub format: Option<ReadFormat>,
    /// A relationship path to follow from the node besides the context paths
    /// its type declares (repeatable): relationship names joined by `.`,
    /// e.g. `project` or `spec.decisions`. A name is one the node's type
    /// declares, a declared reverse name, or a built-in one (`has_child`,
    /// `child_of`, `member_of`, `mentions`, …). `*` after a name follows it
    /// repeatedly: `child_of*` reaches every ancestor. A name the type does
    /// not declare is an error.
    #[arg(long = "follow", value_name = "RELATIONSHIP_PATH", value_parser = parse_path)]
    pub follow: Vec<RelationshipPath>,
    /// Print the read's version and nothing else. The version changes when
    /// the node, a node the read returns (its body included), or a skill
    /// that applies to it changes: compare it with the one an earlier read
    /// with the same flags printed.
    #[arg(long = "version-only")]
    pub version_only: bool,
    /// Write the result to this file, in the chosen form, instead of
    /// printing it.
    #[arg(long, value_name = "FILE", conflicts_with = "version_only")]
    pub export: Option<std::path::PathBuf>,
}

impl ReadArgs {
    /// The body depth to ask the daemon for: unset is its default.
    pub fn depth(&self) -> Option<u32> {
        if self.no_children {
            Some(0)
        } else {
            self.depth
        }
    }

    /// The `--follow` paths as the daemon takes them.
    pub fn paths_json(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.follow)?)
    }

    /// Whether any flag of a read was given.
    pub fn is_set(&self) -> bool {
        self.depth.is_some()
            || self.no_children
            || self.format.is_some()
            || !self.follow.is_empty()
            || self.version_only
            || self.export.is_some()
    }
}

/// Print `rendered`, or write it to `export` and say where on stderr.
pub(crate) fn emit(rendered: &str, export: Option<&std::path::Path>) -> Result<()> {
    match export {
        None => {
            print!("{rendered}");
            Ok(())
        }
        Some(path) => {
            std::fs::write(path, rendered)
                .with_context(|| format!("writing {}", path.display()))?;
            eprintln!("wrote {} ({} bytes)", path.display(), rendered.len());
            Ok(())
        }
    }
}

fn parse_path(s: &str) -> Result<RelationshipPath, String> {
    s.parse()
}

fn parse_content(s: &str) -> Result<String, String> {
    refuse_flag_as_value("--content", s)
}

/// Text may begin with a dash, so the word after a flag that takes text is
/// taken as its value even when it is another flag. A value that is nothing
/// but a flag is therefore refused, in either spelling (`--dry-run`,
/// `--version=3`): the flag's own value was left out, and taking it would
/// write those characters and drop what the other flag asked for
/// (`--content --dry-run` would write, not preview).
pub(crate) fn refuse_flag_as_value(flag: &str, s: &str) -> Result<String, String> {
    let is_one_word = !s.contains(char::is_whitespace);
    let is_flag = is_one_word
        && s.strip_prefix("--").is_some_and(|rest| {
            let name = rest.split('=').next().unwrap_or(rest);
            name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        });
    if is_flag {
        return Err(format!(
            "`{s}` is a flag, not text: the value after {flag} is missing. To mean those \
             characters, give them with some of the text around them"
        ));
    }
    Ok(s.to_string())
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Node type, e.g. `text`, `task`, `date`.
    #[arg(long = "type")]
    pub node_type: String,
    /// Content (plain text or markdown). A single block with `--type text`
    /// becomes the node type and content an import of it gives (`## x` a
    /// `header`, `- [ ] x` a `checkbox`, a bullet line a `text` without its
    /// marker, a plain line stays `text`); another document type keeps its type
    /// and takes the line as its title. For a document type (`text`, `task`,
    /// `project`, `spec`, `decision`) given more than one block, the
    /// first line is the node's content (a leading `#` marker is dropped) and
    /// the rest is parsed into child nodes, as `import file` parses it; a
    /// leading `---` front matter block becomes properties of the node. The
    /// first line must be a plain line or a heading, and a `---` block that is
    /// not a YAML mapping is refused; nothing is created.
    /// Other types keep multi-line content as one node. Omit for a type with
    /// a title template (e.g. `person`): its name comes from the template's
    /// fields, set with `--property`, and content is rejected. A value may
    /// begin with a dash, as a checklist item or a list line does.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_content)]
    pub content: Option<String>,
    /// Parent node ID (omit to create a root node).
    #[arg(long)]
    pub parent: Option<String>,
    /// Set one or more properties: `--property key=value` (repeatable). Values
    /// are parsed as JSON when possible (numbers, booleans, `null`, arrays,
    /// objects), otherwise treated as a plain string. A link field takes
    /// `{"title":"…","url":"…"}` or a bare absolute URL (its own title).
    /// Required this way for
    /// any schema field that is `required` with no default — validation runs
    /// at create time, so there is no way to supply it afterward via `update`.
    #[arg(long = "property", value_parser = parse_property)]
    pub properties: Vec<(String, serde_json::Value)>,
    /// Set several properties at once from one JSON object:
    /// `--properties '{"key":"value"}'`. Each value keeps the JSON type it is
    /// written with, so this is the form for nested values and for a string
    /// that reads as a number (`{"estimate":"3"}`). May be combined with
    /// `--property`, which wins for a key given both ways.
    #[arg(long = "properties", value_name = "JSON", value_parser = parse_properties_object)]
    pub properties_json: Option<serde_json::Map<String, serde_json::Value>>,
    /// Collection path to file the node under, `:`-delimited for hierarchy
    /// (e.g. `docs:rust`) — the same syntax `import` and `search` take.
    /// Missing segments are created. Repeatable to join several collections
    /// in one call. Mutually exclusive with --collection-id.
    #[arg(
        long = "collection",
        value_name = "PATH",
        conflicts_with = "collection_ids"
    )]
    pub collections: Vec<String>,
    /// Collection ID to file the node under (repeatable). Prefer
    /// --collection, which takes a readable path and needs no lookup.
    #[arg(long = "collection-id", value_name = "ID")]
    pub collection_ids: Vec<String>,
    /// Link the new node to another as it is created:
    /// `--relationship <relationship-name>=<id>` (repeatable). The name is any
    /// relationship the new node's type may use, a reverse name such as
    /// `project` included, or a built-in one (`member_of`, `mentions`). The
    /// node and its links are created together: when a name, a target or a
    /// rule refuses one, nothing is created and the error names the pair.
    #[arg(long = "relationship", value_name = "NAME=ID", value_parser = parse_relationship)]
    pub relationships: Vec<(String, String)>,
}

#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// Node ID to update.
    pub id: String,
    /// New content. Omit to leave content unchanged (e.g. when only setting
    /// properties). A value may begin with a dash, as a checklist item or a
    /// list line does.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_content)]
    pub content: Option<String>,
    /// Set one or more properties: `--property key=value` (repeatable). Values
    /// are parsed as JSON when possible (numbers, booleans, `null`, arrays,
    /// objects), otherwise treated as a plain string. A link field takes
    /// `{"title":"…","url":"…"}` or a bare absolute URL (its own title).
    /// Deep-merged into the
    /// node's existing properties (unspecified keys are left untouched). Do
    /// NOT use this to change a task's status; use `node set-status` instead.
    #[arg(long = "property", value_parser = parse_property)]
    pub properties: Vec<(String, serde_json::Value)>,
    /// Set several properties at once from one JSON object:
    /// `--properties '{"key":"value"}'`, deep-merged like `--property`. Each
    /// value keeps the JSON type it is written with. May be combined with
    /// `--property`, which wins for a key given both ways.
    #[arg(long = "properties", value_name = "JSON", value_parser = parse_properties_object)]
    pub properties_json: Option<serde_json::Map<String, serde_json::Value>>,
    /// Remove a property from the node: `--unset-property key` (repeatable).
    /// The key is deleted, not set to null, through the same validation,
    /// version check and events as any other update; a required field cannot
    /// be removed. A key the node does not hold is left as it is. Applied
    /// after --property/--properties, which may not name the same key. Needs
    /// a daemon from the same release as this CLI: an older one would
    /// ignore it, so the command checks the result and fails if the key is
    /// still there.
    #[arg(long = "unset-property", value_name = "KEY")]
    pub unset_properties: Vec<String>,
    /// Collection path to add the node to, `:`-delimited for hierarchy
    /// (e.g. `docs:rust`). Missing segments are created. Repeatable.
    /// Mutually exclusive with --collection-id.
    #[arg(
        long = "collection",
        value_name = "PATH",
        conflicts_with = "collection_ids"
    )]
    pub collections: Vec<String>,
    /// Collection ID to add the node to (repeatable). Prefer --collection.
    #[arg(long = "collection-id", value_name = "ID")]
    pub collection_ids: Vec<String>,
    /// Collection ID to remove the node from (repeatable).
    #[arg(long = "remove-collection-id", value_name = "ID")]
    pub remove_collection_ids: Vec<String>,
    /// The node version you read. Updates only if the node is still at it;
    /// otherwise nothing is written and the current version is reported.
    /// Omit to update whatever is current.
    #[arg(long)]
    pub version: Option<i64>,
    /// Evaluate the update without making it: prints whether a rule would
    /// reject it, and the rule's message if so. Nothing is written and the
    /// version does not change. It predicts rejections only, and it is a
    /// prediction: the graph can change before you make the write, and the
    /// rule on the write is what decides. Collection changes are not
    /// evaluated.
    #[arg(
        long = "dry-run",
        conflicts_with_all = ["collections", "collection_ids", "remove_collection_ids"]
    )]
    pub dry_run: bool,
}

/// The text `--replace` looks for. Empty text is everywhere in a node, so it
/// names no one place.
fn parse_old_text(s: &str) -> Result<String, String> {
    if s.is_empty() {
        return Err("the text to replace must not be empty".to_string());
    }
    refuse_flag_as_value("--replace", s)
}

fn parse_new_text(s: &str) -> Result<String, String> {
    refuse_flag_as_value("--with", s)
}

#[derive(Args, Debug)]
pub struct EditArgs {
    /// Node ID to edit.
    pub id: String,
    /// The text to replace, exactly as the node's content has it, line breaks
    /// included. It is plain text, not a pattern. Only the node's own content
    /// is searched: not its properties, and not the nodes under it. It must
    /// appear exactly once; otherwise nothing is written and the error says
    /// how many times it was found.
    #[arg(long, value_name = "OLD", allow_hyphen_values = true, value_parser = parse_old_text)]
    pub replace: String,
    /// The text to put in its place. Give `--with ""` to remove the old text.
    #[arg(
        long = "with",
        value_name = "NEW",
        allow_hyphen_values = true,
        value_parser = parse_new_text
    )]
    pub with_text: String,
    /// The node version you read. Edits only if the node is still at it;
    /// otherwise nothing is written and the current version is reported.
    /// Omit to edit whatever is current.
    #[arg(long)]
    pub version: Option<i64>,
}

/// `content` with its one occurrence of `old` replaced by `new`. When `old`
/// does not appear exactly once, the error is the number of places it starts
/// at: occurrences that overlap each count, since any of them could be the
/// one meant.
fn replace_only_occurrence(content: &str, old: &str, new: &str) -> Result<String, usize> {
    let mut starts = content
        .char_indices()
        .map(|(at, _)| at)
        .filter(|&at| content[at..].starts_with(old));
    let Some(at) = starts.next() else {
        return Err(0);
    };
    match starts.count() {
        0 => Ok([&content[..at], new, &content[at + old.len()..]].concat()),
        others => Err(others + 1),
    }
}

fn text_not_found_once(node_id: &str, found: usize) -> anyhow::Error {
    let advice = if found == 0 {
        "Copy the text as the node's content has it, line breaks and all."
    } else {
        "Include more of the text around the place you mean."
    };
    anyhow::anyhow!(
        "The text to replace was found {found} times in the content of node {node_id}; it must \
         appear exactly once. Nothing was written. {advice}"
    )
}

/// Refuses a key that is both set and unset in one command: the order the
/// two apply in is not something to guess at.
fn ensure_unset_keys_not_also_set(
    unset: &[String],
    object: Option<&serde_json::Map<String, serde_json::Value>>,
    entries: &[(String, serde_json::Value)],
) -> Result<()> {
    for key in unset {
        if entries.iter().any(|(k, _)| k == key) || object.is_some_and(|o| o.contains_key(key)) {
            anyhow::bail!("'{key}' is both set and unset in one update; give it once");
        }
    }
    Ok(())
}

/// The keys of `unset` that `node` still holds, read the way every command
/// prints the node's properties: flattened from the wire's per-type layout.
fn keys_still_present<'a>(node: &NodeData, unset: &'a [String]) -> Vec<&'a str> {
    let Ok(stored) = serde_json::from_str::<serde_json::Value>(&node.properties) else {
        return Vec::new();
    };
    let properties = nodespace_types::flatten_namespaced_properties(&stored, &node.node_type);
    unset
        .iter()
        .filter(|k| properties.get(k.as_str()).is_some())
        .map(String::as_str)
        .collect()
}

/// An older daemon does not know `unset_properties` and ignores it, so the
/// node it returns still holds the key. Said as an error rather than printed
/// as if the write had done what was asked.
fn unset_not_applied(node_id: &str, keys: &[&str]) -> anyhow::Error {
    anyhow::anyhow!(
        "{node_id} still has {}: the daemon did not remove it. A daemon older than this CLI \
         ignores --unset-property; update NodeSpace so both come from the same release.",
        keys.iter()
            .map(|k| format!("'{k}'"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn ensure_unset_applied(node: &NodeData, unset: &[String]) -> Result<()> {
    let present = keys_still_present(node, unset);
    if present.is_empty() {
        Ok(())
    } else {
        Err(unset_not_applied(&node.id, &present))
    }
}

/// Parses a `key=value` CLI arg into (key, JSON value). `value` is parsed as
/// JSON when possible so numbers/booleans/null/arrays/objects round-trip
/// without extra quoting; falls back to a plain string otherwise.
fn parse_property(s: &str) -> Result<(String, serde_json::Value), String> {
    let (key, value) = s
        .split_once('=')
        .ok_or_else(|| format!("expected key=value, got '{s}'"))?;
    if key.is_empty() {
        return Err(format!("property key must not be empty in '{s}'"));
    }
    let parsed = serde_json::from_str(value)
        .unwrap_or_else(|_| serde_json::Value::String(value.to_string()));
    Ok((key.to_string(), parsed))
}

/// Parses one `--relationship name=id`: the name before the first `=`, the
/// target node's id after it.
fn parse_relationship(s: &str) -> Result<(String, String), String> {
    let (name, target) = s
        .split_once('=')
        .ok_or_else(|| format!("expected <relationship-name>=<id>, got '{s}'"))?;
    if name.is_empty() || target.is_empty() {
        return Err(format!(
            "expected <relationship-name>=<id> with both parts given, got '{s}'"
        ));
    }
    Ok((name.to_string(), target.to_string()))
}

/// Parses the `--properties` JSON object. Anything but an object is refused
/// here, so a mistyped blob fails as a usage error instead of reaching the
/// daemon.
fn parse_properties_object(s: &str) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match serde_json::from_str(s) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => Err("expected a JSON object, e.g. '{\"key\":\"value\"}'".to_string()),
        Err(e) => Err(format!("invalid JSON: {e}")),
    }
}

/// The properties a `create` or `update` sends: the `--properties` object
/// with each `--property` entry laid over it. `None` when neither was given.
fn merge_properties(
    object: Option<serde_json::Map<String, serde_json::Value>>,
    entries: Vec<(String, serde_json::Value)>,
) -> Option<String> {
    if object.is_none() && entries.is_empty() {
        return None;
    }
    let mut map = object.unwrap_or_default();
    map.extend(entries);
    Some(serde_json::Value::Object(map).to_string())
}

#[derive(Args, Debug)]
pub struct SetStatusArgs {
    /// Task node ID.
    pub id: String,
    /// New status. Must be one of the values the `task` schema's `status`
    /// field declares — the built-ins (open, in_progress, needs_input,
    /// in_review, done, cancelled) plus any added since. An invalid value is
    /// rejected with the current list.
    pub status: String,
    /// The task version you read. Sets the status only if the task is still
    /// at it; otherwise nothing is written and the current version is
    /// reported. Omit to update whatever is current.
    #[arg(long)]
    pub version: Option<i64>,
    /// Evaluate the change without making it: prints whether a rule would
    /// reject it, and the rule's message if so. Nothing is written and the
    /// version does not change. It predicts rejections only, and it is a
    /// prediction: the graph can change before you make the write, and the
    /// rule on the write is what decides.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

#[derive(Args, Debug)]
pub struct MoveArgs {
    /// Node ID to move.
    pub id: String,
    /// New parent node ID. Omit (with `--root` also omitted) to keep the
    /// current parent and only change the position among its siblings.
    #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub parent: Option<String>,
    /// Make the node a root node (no parent). Root nodes have no order, so
    /// this takes no position.
    #[arg(long, conflicts_with_all = ["parent", "first", "after"])]
    pub root: bool,
    /// Place the node first among its siblings. With neither `--first` nor
    /// `--after`, a node given a new parent is placed last.
    #[arg(long, conflicts_with = "after")]
    pub first: bool,
    /// Place the node directly after this sibling, which must be a child of
    /// the parent the node ends up under.
    #[arg(
        long,
        value_name = "SIBLING_ID",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    pub after: Option<String>,
    /// The node version you read. Moves only if the node is still at it;
    /// otherwise nothing is written and the current version is reported.
    /// Omit to move whatever is current.
    #[arg(long)]
    pub version: Option<i64>,
}

#[derive(Args, Debug)]
pub struct DeleteArgs {
    /// Node ID to delete.
    pub id: String,
    /// The node version its preview showed. Deletes only if it still matches.
    #[arg(long, requires = "descendants")]
    pub version: Option<i64>,
    /// The nested-node count its preview showed. Deletes only if it still
    /// matches.
    #[arg(long, requires = "version")]
    pub descendants: Option<u64>,
    /// The global `--socket`/`--database` flags this run was given, repeated
    /// in the preview's delete command so it reaches the same database. Set
    /// by dispatch, not parsed.
    #[arg(skip)]
    pub routing: Vec<String>,
}

#[derive(Args, Debug)]
pub struct ChildrenArgs {
    /// Parent node ID.
    pub id: String,
}

#[derive(Args, Debug)]
pub struct QueryArgs {
    /// Filter by exact node ID.
    #[arg(long)]
    pub id: Option<String>,
    /// Filter nodes that mention this node ID.
    #[arg(long)]
    pub mentioned_by: Option<String>,
    /// Filter by substring in content.
    #[arg(long)]
    pub content_contains: Option<String>,
    /// Filter by substring in title.
    #[arg(long)]
    pub title_contains: Option<String>,
    /// Filter by node type (e.g. `text`, `task`).
    #[arg(long = "type")]
    pub node_type: Option<String>,
    /// Maximum number of results (0 = server default).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..))]
    pub limit: u32,
    /// Result offset for pagination.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..))]
    pub offset: u32,
    /// Show where each match sits: the id and title of its root node (a root
    /// names itself) and, with `--content-contains`, a short snippet around the
    /// matched text. Use it instead of walking up from each match.
    #[arg(long)]
    pub with_root: bool,
}

#[derive(Args, Debug)]
pub struct BatchGetArgs {
    /// Node IDs to fetch (repeatable: --id <id1> --id <id2>).
    #[arg(long = "id", required = true)]
    pub ids: Vec<String>,
}

#[derive(Args, Debug)]
pub struct BatchUpdateArgs {
    /// JSON-encoded array of update objects: [{"node_id":"…","content":"…","version":N}].
    /// Each item may have: node_id (required), version (optional; an omitted or null version means unguarded: the item updates whatever is current), content, node_type, properties, unset_properties (an array of property keys to remove, not set to null; a key the node does not hold is left as it is). A daemon older than this CLI ignores unset_properties; the command then fails after the write, reporting the key still present.
    #[arg(long)]
    pub updates: String,
}

pub async fn run(
    client: &mut NodeClient,
    action: NodeAction,
    json: bool,
    journal: &WriteJournal,
) -> Result<()> {
    match action {
        NodeAction::Get(args) => get(client, args, json).await,
        NodeAction::Create(args) => create(client, args, json, journal).await,
        NodeAction::Update(args) => update(client, args, json, journal).await,
        NodeAction::Edit(args) => edit(client, args, json, journal).await,
        NodeAction::SetStatus(args) => set_status(client, args, json, journal).await,
        NodeAction::Move(args) => move_node(client, args, json, journal).await,
        NodeAction::Delete(args) => delete(client, args, json).await,
        NodeAction::Children(args) => children(client, args, json).await,
        NodeAction::Query(args) => query(client, args, json).await,
        NodeAction::BatchGet(args) => batch_get(client, args, json).await,
        NodeAction::BatchUpdate(args) => batch_update(client, args, json, journal).await,
    }
}

async fn get(client: &mut NodeClient, args: GetArgs, json: bool) -> Result<()> {
    // A version-only read is printed, never exported.
    let export = (!args.read.version_only)
        .then(|| args.read.export.clone())
        .flatten();
    emit(&render_get(client, args, json).await?, export.as_deref())
}

/// What `node get` prints: the node read, and with `--comments` the comments
/// on it and on every node under it.
pub async fn render_get(client: &mut NodeClient, args: GetArgs, json: bool) -> Result<String> {
    let format = ReadFormat::chosen(args.read.format, json)?;
    let id = args.id.clone();
    let response = client
        .get_node_context(GetNodeContextRequest {
            node_id: args.id,
            paths_json: Some(args.read.paths_json()?),
            version_only: args.read.version_only,
            depth: args.read.depth(),
        })
        .await
        .map_err(|status| match status.code() {
            tonic::Code::NotFound if is_missing_node(&status, &id) => {
                if format == ReadFormat::Json {
                    println!("{:#}", missing_node_json(&id));
                }
                anyhow::anyhow!("{}", status.message())
            }
            // The daemon's message names the path, the node, or the ids an
            // ambiguous prefix matches.
            tonic::Code::InvalidArgument | tonic::Code::NotFound => {
                anyhow::anyhow!("{}", status.message())
            }
            _ => anyhow::Error::new(status).context("GetNodeContext RPC failed"),
        })?
        .into_inner();

    if args.read.version_only {
        return output::render_node_read_version(&response, format);
    }
    // Read from the id the read resolved, since the one given may be a
    // prefix. The evidence for an acceptance item is a comment on its
    // checkbox, two levels under an issue, so the whole subtree is read.
    let comments = if args.comments {
        let root_id = response
            .node
            .as_ref()
            .and_then(|node| node.node.as_ref())
            .map(|node| node.id.clone())
            .context("daemon returned no node")?;
        Some(
            client
                .get_root_comments(GetRootCommentsRequest { root_id })
                .await
                .context("GetRootComments RPC failed")?
                .into_inner()
                .comments,
        )
    } else {
        None
    };
    output::render_node_read(&response, comments.as_deref(), format)
}

/// Whether a failed context read is the node itself not existing, and not a
/// node a path reached: the daemon's message names the id that is missing.
fn is_missing_node(status: &tonic::Status, id: &str) -> bool {
    status.code() == tonic::Code::NotFound && status.message() == format!("Not found: {id}")
}

/// A missing node as structured output, in the shape `version_conflict` uses:
/// a caller watching a node tells a deleted one from a failed read.
fn missing_node_json(id: &str) -> serde_json::Value {
    json!({ "error": "not_found", "node_id": id })
}

async fn create(
    client: &mut NodeClient,
    args: CreateArgs,
    json: bool,
    journal: &WriteJournal,
) -> Result<()> {
    let properties = merge_properties(args.properties_json, args.properties).unwrap_or_default();
    let requested_type = args.node_type.clone();

    let response = client
        .create_document(CreateNodeRequest {
            node_type: args.node_type,
            content: args.content.unwrap_or_default(),
            parent_id: args.parent,
            properties,
            collections: args.collections,
            collection_ids: args.collection_ids,
            lifecycle_status: None,
            id: None,
            position: None, // CLI create defaults to End
            relationships: args
                .relationships
                .into_iter()
                .map(|(name, target_id)| NewNodeRelationship { name, target_id })
                .collect(),
            compare_skills: true,
        })
        .await
        .context("CreateNode RPC failed")?
        .into_inner();

    let node = response.node_data.context("daemon returned no node_data")?;
    journal.record(&node.id, node.version);
    if let Some(note) = created_type_note(&requested_type, &node.node_type) {
        eprintln!("{note}");
    }
    output::print_saved_node(&node, response.skill_comparison.as_ref(), json)
}

/// The note that names the type a create made when it is not the one asked
/// for: one block of markup given as `text` becomes the node it stands for.
fn created_type_note(requested: &str, created: &str) -> Option<String> {
    (requested != created).then(|| {
        format!(
            "created a `{}` node, not `{}`: the content is read as markdown",
            crate::commands::skill::sanitize_for_terminal(created),
            requested
        )
    })
}

async fn update(
    client: &mut NodeClient,
    args: UpdateArgs,
    json: bool,
    journal: &WriteJournal,
) -> Result<()> {
    if args.content.is_none()
        && args.properties.is_empty()
        && args
            .properties_json
            .as_ref()
            .is_none_or(|map| map.is_empty())
        && args.collections.is_empty()
        && args.collection_ids.is_empty()
        && args.remove_collection_ids.is_empty()
        && args.unset_properties.is_empty()
    {
        anyhow::bail!(
            "update requires --content, --property, --properties, --unset-property, --collection, --collection-id, or --remove-collection-id"
        );
    }
    ensure_unset_keys_not_also_set(
        &args.unset_properties,
        args.properties_json.as_ref(),
        &args.properties,
    )?;

    let unset_properties = args.unset_properties;
    let properties = merge_properties(args.properties_json, args.properties);

    let request = UpdateNodeRequest {
        node_id: args.id,
        version: args.version, // unset: the server reads the current version
        node_type: None,
        content: args.content,
        properties,
        add_to_collections: args.collections,
        add_to_collection_ids: args.collection_ids,
        remove_from_collection_ids: args.remove_collection_ids,
        lifecycle_status: None,
        typed_client: false,
        unset_properties: unset_properties.clone(),
        compare_skills: true,
    };
    if args.dry_run {
        return dry_run(client, request, json).await;
    }

    let response = client
        .update_node(request)
        .await
        .map_err(|status| write_refused(status, "UpdateNode", json))?
        .into_inner();

    let node = response.node_data.context("daemon returned no node_data")?;
    journal.record(&node.id, node.version);
    ensure_unset_applied(&node, &unset_properties)?;
    output::print_saved_node(&node, response.skill_comparison.as_ref(), json)
}

/// An edit is a read, a replacement in the content read, and an ordinary
/// `UpdateNode` at the version read, so it writes only over the content the
/// text was found in, under every rule an update is held to.
async fn edit(
    client: &mut NodeClient,
    args: EditArgs,
    json: bool,
    journal: &WriteJournal,
) -> Result<()> {
    let node = client
        .get_node(GetNodeRequest { node_id: args.id })
        .await
        .context("GetNode RPC failed")?
        .into_inner()
        .node_data
        .context("daemon returned no node_data")?;
    // Ahead of the search: on a node that has moved on, whether the text is
    // there says nothing about the node the caller read.
    if let Some(given_version) = args.version.filter(|v| *v != node.version) {
        let conflict = VersionConflict {
            node_id: node.id,
            given_version,
            current_version: node.version,
        };
        return Err(conflict.report(json));
    }
    let content = replace_only_occurrence(&node.content, &args.replace, &args.with_text)
        .map_err(|found| text_not_found_once(&node.id, found))?;

    let response = client
        .update_node(UpdateNodeRequest {
            node_id: node.id,
            version: Some(node.version),
            content: Some(content),
            compare_skills: true,
            ..Default::default()
        })
        .await
        .map_err(|status| write_refused(status, "UpdateNode", json))?
        .into_inner();

    let node = response.node_data.context("daemon returned no node_data")?;
    journal.record(&node.id, node.version);
    output::print_saved_node(&node, response.skill_comparison.as_ref(), json)
}

/// Ask the daemon what the rules would say to `request`, and print it. The
/// command succeeds whichever way the answer goes: a predicted rejection is
/// the answer asked for, not a failure.
async fn dry_run(client: &mut NodeClient, request: UpdateNodeRequest, json: bool) -> Result<()> {
    let response = client
        .dry_run_update_node(request)
        .await
        .map_err(|status| write_refused(status, "DryRunUpdateNode", json))?
        .into_inner();
    output::print_dry_run(&response, json)
}

async fn set_status(
    client: &mut NodeClient,
    args: SetStatusArgs,
    json: bool,
    journal: &WriteJournal,
) -> Result<()> {
    // No client-side vocabulary check: `task.status` is `extensible: true`
    // (schema update's `add_field_values`), so the daemon's live schema —
    // not a list baked into this binary — is the only source of truth for
    // which values are valid. An invalid value comes back from the RPC
    // below as an InvalidArgument status naming the value and the current
    // list (the update pipeline's enum check).
    let properties = json!({ "status": args.status }).to_string();

    let request = UpdateNodeRequest {
        compare_skills: false,
        node_id: args.id,
        version: args.version, // unset: the server reads the current version
        node_type: None,
        content: None,
        properties: Some(properties),
        add_to_collections: Vec::new(),
        add_to_collection_ids: Vec::new(),
        remove_from_collection_ids: Vec::new(),
        lifecycle_status: None,
        typed_client: false,
        unset_properties: Vec::new(),
    };
    if args.dry_run {
        return dry_run(client, request, json).await;
    }

    let response = client
        .update_node(request)
        .await
        .map_err(|status| write_refused(status, "UpdateNode", json))?
        .into_inner();

    let node = response.node_data.context("daemon returned no node_data")?;
    journal.record(&node.id, node.version);
    output::print_node(&node, json)
}

/// A write the daemon refused because the node has changed since the version
/// the caller named (ADR-094 §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionConflict {
    pub node_id: String,
    /// The version the caller gave.
    pub given_version: i64,
    /// The version the node is at now.
    pub current_version: i64,
}

impl VersionConflict {
    /// The conflict a failed update carries, if that is why it failed. The
    /// daemon reports one as `ABORTED` with the versions in a metadata header.
    pub fn from_status(status: &tonic::Status) -> Option<Self> {
        if status.code() != tonic::Code::Aborted {
            return None;
        }
        let header = status.metadata().get("x-version-conflict")?.to_str().ok()?;
        let payload: serde_json::Value = serde_json::from_str(header).ok()?;
        Some(Self {
            node_id: payload.get("node_id")?.as_str()?.to_string(),
            given_version: payload.get("expected")?.as_i64()?,
            current_version: payload.get("actual")?.as_i64()?,
        })
    }

    /// What the caller is told: which node, the version given, the version
    /// it is at now, and that nothing was written.
    pub fn message(&self) -> String {
        format!(
            "Node {} has changed since it was read: version {} was given and it is now at \
             version {}. Nothing was written. Read the node again before deciding what to do.",
            self.node_id, self.given_version, self.current_version
        )
    }

    /// The same as structured output, for `--json`.
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "error": "version_conflict",
            "node_id": self.node_id,
            "given_version": self.given_version,
            "current_version": self.current_version,
            "message": self.message(),
        })
    }

    /// The error the command fails with; under `--json` the conflict is also
    /// printed as structured output.
    fn report(&self, json: bool) -> anyhow::Error {
        if json {
            println!("{:#}", self.to_json());
        }
        anyhow::anyhow!(self.message())
    }
}

/// The error for a failed versioned write (`rpc` names it). A version conflict
/// is reported as what it is, and under `--json` also printed as structured
/// output; any other failure keeps the daemon's status in its chain.
fn write_refused(status: tonic::Status, rpc: &str, json: bool) -> anyhow::Error {
    match VersionConflict::from_status(&status) {
        Some(conflict) => conflict.report(json),
        None => anyhow::Error::new(status).context(format!("{rpc} RPC failed")),
    }
}

/// A new parent (or `--root`) is a `MoveNode`; a position alone is a
/// `ReorderNode` under the parent the node already has.
async fn move_node(
    client: &mut NodeClient,
    args: MoveArgs,
    json: bool,
    journal: &WriteJournal,
) -> Result<()> {
    use nodespace_daemon::nodespace::move_node_request::Position as MovePosition;
    use nodespace_daemon::nodespace::reorder_node_request::Position as ReorderPosition;

    let reparent = args.parent.is_some() || args.root;
    if !reparent && !args.first && args.after.is_none() {
        anyhow::bail!("move requires --parent, --root, --first, or --after");
    }

    // `MoveNode` places a node last when the sibling it names is not under the
    // parent, so a mistyped `--after` is caught here. `ReorderNode` refuses
    // one itself.
    if let (Some(parent), Some(sibling)) = (&args.parent, &args.after) {
        require_child_of(client, sibling, parent, &args.id).await?;
    }

    // Both RPCs take the version they write at; without `--version` that is
    // whatever the node is at now.
    let version = match args.version {
        Some(version) => version,
        None => {
            client
                .get_node(GetNodeRequest {
                    node_id: args.id.clone(),
                })
                .await
                .context("GetNode RPC failed")?
                .into_inner()
                .node_data
                .context("daemon returned no node_data")?
                .version
        }
    };

    if reparent {
        let position = match (args.first, args.after) {
            (true, _) => Some(MovePosition::Beginning(true)),
            (false, Some(sibling)) => Some(MovePosition::After(sibling)),
            (false, None) => None, // the server places it last
        };
        let response = client
            .move_node(MoveNodeRequest {
                node_id: args.id,
                version,
                new_parent_id: args.parent, // unset with `--root`
                position,
            })
            .await
            .map_err(|status| write_refused(status, "MoveNode", json))?
            .into_inner();

        let node = response.node_data.context("daemon returned no node_data")?;
        journal.record(&node.id, node.version);
        return output::print_node(&node, json);
    }

    let position = match args.after {
        Some(sibling) => ReorderPosition::After(sibling),
        None => ReorderPosition::Beginning(true),
    };
    client
        .reorder_node(ReorderNodeRequest {
            node_id: args.id.clone(),
            version,
            position: Some(position),
        })
        .await
        .map_err(|status| write_refused(status, "ReorderNode", json))?;

    // ReorderNode returns nothing; read the node back for its new version.
    let node = client
        .get_node(GetNodeRequest { node_id: args.id })
        .await
        .context("GetNode RPC failed")?
        .into_inner()
        .node_data
        .context("daemon returned no node_data")?;
    journal.record(&node.id, node.version);
    output::print_node(&node, json)
}

/// Fail unless `sibling` is a child of `parent` other than `node` itself.
async fn require_child_of(
    client: &mut NodeClient,
    sibling: &str,
    parent: &str,
    node: &str,
) -> Result<()> {
    if sibling == node {
        anyhow::bail!("Node {node} cannot be placed after itself");
    }
    let children = client
        .get_children(GetChildrenRequest {
            node_id: parent.to_string(),
        })
        .await
        .context("GetChildren RPC failed")?
        .into_inner()
        .nodes;
    if !children.iter().any(|child| child.id == sibling) {
        anyhow::bail!(
            "Node {sibling} is not a child of {parent}; a node can only be placed after a child \
             of the parent it goes under. Nothing was written."
        );
    }
    Ok(())
}

/// A delete names what it removes before it removes it (ADR-080): the bare
/// form previews, and only the form carrying the preview's version and
/// nested-node count deletes — refused if either has changed since.
async fn delete(client: &mut NodeClient, args: DeleteArgs, json: bool) -> Result<()> {
    let dry_run = args.descendants.is_none();
    let response = client
        .delete_node(DeleteNodeRequest {
            node_id: args.id,
            version: args.version,
            dry_run,
            expected_descendant_count: args.descendants,
            expected_node_type: None,
        })
        .await
        .context("DeleteNode RPC failed")?
        .into_inner();

    if dry_run {
        output::print_delete_preview(&response, &args.routing, json)
    } else {
        output::print_delete(&response, json)
    }
}

async fn children(client: &mut NodeClient, args: ChildrenArgs, json: bool) -> Result<()> {
    let response = client
        .get_children(GetChildrenRequest { node_id: args.id })
        .await
        .context("GetChildren RPC failed")?
        .into_inner();

    output::print_node_list(&response, json)
}

async fn query(client: &mut NodeClient, args: QueryArgs, json: bool) -> Result<()> {
    let response = client
        .query_nodes_simple(QueryNodesSimpleRequest {
            own_scope: false,
            include_archived: false,
            with_root: args.with_root,
            id: args.id,
            mentioned_by: args.mentioned_by,
            content_contains: args.content_contains,
            title_contains: args.title_contains,
            node_type: args.node_type,
            limit: args.limit,
            offset: args.offset,
            // No CLI flag for this yet — the server's deterministic default
            // (created ascending) is fine for ad hoc querying.
            order_by: NodeSortOrder::Unspecified as i32,
        })
        .await
        .context("QueryNodesSimple RPC failed")?
        .into_inner();

    output::print_node_list(&response, json)
}

async fn batch_get(client: &mut NodeClient, args: BatchGetArgs, json: bool) -> Result<()> {
    let response = client
        .get_nodes_batch(GetNodesBatchRequest { node_ids: args.ids })
        .await
        .context("GetNodesBatch RPC failed")?
        .into_inner();

    if json {
        let nodes: Vec<_> = response.nodes.iter().map(output::node_to_json).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "count": response.count,
                "nodes": nodes,
                "not_found": response.not_found,
            }))?
        );
    } else {
        println!(
            "{} found, {} not found:",
            response.count,
            response.not_found.len()
        );
        for node in &response.nodes {
            println!();
            crate::output::print_node(node, false)?;
        }
        if !response.not_found.is_empty() {
            println!("\nNot found:");
            for id in &response.not_found {
                println!("  {id}");
            }
        }
    }
    Ok(())
}

/// Parses `--updates` into batch items, validating the whole input before any
/// item is sent. A key that is present and not null must have its documented
/// type, and unknown keys are rejected: a mistyped `version` that was dropped
/// would turn a guarded write into an unguarded one.
fn parse_batch_updates(input: &str) -> Result<Vec<nodespace_daemon::nodespace::BatchUpdateItem>> {
    use nodespace_daemon::nodespace::BatchUpdateItem;

    const KNOWN_KEYS: [&str; 6] = [
        "node_id",
        "version",
        "content",
        "node_type",
        "properties",
        "unset_properties",
    ];

    let raw: serde_json::Value =
        serde_json::from_str(input).context("--updates must be a JSON array of update objects")?;
    let arr = raw.as_array().context("--updates must be a JSON array")?;

    let mut updates: Vec<BatchUpdateItem> = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .with_context(|| format!("updates[{i}] must be a JSON object"))?;
        if let Some(key) = obj.keys().find(|k| !KNOWN_KEYS.contains(&k.as_str())) {
            anyhow::bail!(
                "updates[{i}] has unknown field '{key}' (expected one of: {})",
                KNOWN_KEYS.join(", ")
            );
        }
        let node_id = item["node_id"]
            .as_str()
            .with_context(|| format!("updates[{i}] missing string field 'node_id'"))?
            .to_string();
        let optional = |key: &str| obj.get(key).filter(|v| !v.is_null());
        let version = match optional("version") {
            None => None,
            Some(v) => Some(v.as_i64().with_context(|| {
                format!("updates[{i}] field 'version' must be an integer, got {v}")
            })?),
        };
        let text = |key: &str| -> Result<Option<String>> {
            match optional(key) {
                None => Ok(None),
                Some(v) => v.as_str().map(|s| Some(s.to_string())).with_context(|| {
                    format!("updates[{i}] field '{key}' must be a string, got {v}")
                }),
            }
        };
        let unset_properties = match optional("unset_properties") {
            None => Vec::new(),
            Some(v) => v
                .as_array()
                .and_then(|keys| {
                    keys.iter()
                        .map(|k| k.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .with_context(|| {
                    format!(
                        "updates[{i}] field 'unset_properties' must be an array of strings, got {v}"
                    )
                })?,
        };
        updates.push(BatchUpdateItem {
            node_id,
            version,
            content: text("content")?,
            node_type: text("node_type")?,
            properties: optional("properties").map(|v| v.to_string()),
            unset_properties,
        });
    }
    Ok(updates)
}

async fn batch_update(
    client: &mut NodeClient,
    args: BatchUpdateArgs,
    json: bool,
    journal: &WriteJournal,
) -> Result<()> {
    let updates = parse_batch_updates(&args.updates)?;
    let unsets: Vec<(String, Vec<String>)> = updates
        .iter()
        .filter(|u| !u.unset_properties.is_empty())
        .map(|u| (u.node_id.clone(), u.unset_properties.clone()))
        .collect();

    let response = client
        .update_nodes_batch(UpdateNodesBatchRequest {
            updates,
            compare_skills: true,
        })
        .await
        .context("UpdateNodesBatch RPC failed")?
        .into_inner();
    let read_back = record_batch(client, &response.updated, journal).await;
    let unapplied = batch_unset_not_applied(&unsets, &read_back);

    if json {
        let mut value = json!({
            "count": response.count,
            "updated": response.updated,
            "failed": response.failed.iter().map(|f| json!({
                "node_id": f.node_id,
                "error": f.error,
            })).collect::<Vec<_>>(),
        });
        if !response.skill_comparisons.is_empty() {
            value["skill_comparisons"] =
                output::batch_skill_comparisons_json(&response.skill_comparisons);
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{} node(s) updated", response.count);
        if !response.failed.is_empty() {
            println!("{} failed:", response.failed.len());
            for f in &response.failed {
                println!("  {}: {}", f.node_id, f.error);
            }
        }
        for line in output::batch_skill_comparison_lines(&response.skill_comparisons, &read_back) {
            println!("{line}");
        }
    }
    if let Some(err) = unapplied {
        return Err(err);
    }
    ensure_no_batch_failures(response.failed.len(), response.count)
}

/// The error for the first updated node whose read-back still holds a key its
/// item asked to unset: the sign of a daemon that predates the field.
fn batch_unset_not_applied(
    unsets: &[(String, Vec<String>)],
    read_back: &[NodeData],
) -> Option<anyhow::Error> {
    unsets.iter().find_map(|(id, keys)| {
        let node = read_back.iter().find(|n| &n.id == id)?;
        let present = keys_still_present(node, keys);
        (!present.is_empty()).then(|| unset_not_applied(id, &present))
    })
}

/// Non-zero exit whenever any item of a batch update failed (not found,
/// invalid properties, version conflict). Per-item failures arrive as data in
/// an Ok response, so the exit status has to be derived from them or a script
/// checking it would treat a rejected versioned write as applied.
fn ensure_no_batch_failures(failed: usize, updated: impl std::fmt::Display) -> Result<()> {
    if failed > 0 {
        anyhow::bail!("{failed} batch update item(s) failed ({updated} updated)");
    }
    Ok(())
}

/// Journals the versions a batch update left its nodes at. The response names
/// the nodes and not their versions, so they are read back; a read that fails
/// loses the entries and nothing else. The nodes read are returned. A node another process writes between
/// the batch and the read-back is journaled at that writer's version: the same
/// unversioned read-then-write window the batch itself has.
async fn record_batch(
    client: &mut NodeClient,
    updated: &[String],
    journal: &WriteJournal,
) -> Vec<NodeData> {
    if updated.is_empty() {
        return Vec::new();
    }
    let read = client
        .get_nodes_batch(GetNodesBatchRequest {
            node_ids: updated.to_vec(),
        })
        .await;
    let Ok(response) = read else {
        return Vec::new();
    };
    let nodes = response.into_inner().nodes;
    for node in &nodes {
        journal.record(&node.id, node.version);
    }
    nodes
}

#[cfg(test)]
mod tests {
    use super::{
        created_type_note, is_missing_node, merge_properties, missing_node_json,
        replace_only_occurrence, CreateArgs, EditArgs, NodeAction, VersionConflict,
    };
    use clap::Parser;

    #[test]
    fn the_one_occurrence_is_replaced_and_nothing_else() {
        for (content, old, new, expected) in [
            ("a quick fox", "quick", "slow", "a slow fox"),
            ("quick fox", "quick ", "", "fox"),
            ("one\n- two\nthree", "- two\nthree", "- 2", "one\n- 2"),
            ("日本語のノート", "のノ", "の長いノ", "日本語の長いノート"),
            // Plain text: nothing in either side is a pattern.
            ("cost (a.*) $1", "(a.*)", "$0", "cost $0 $1"),
        ] {
            assert_eq!(
                replace_only_occurrence(content, old, new).as_deref(),
                Ok(expected),
                "{content:?}"
            );
        }
    }

    #[test]
    fn text_that_is_not_there_exactly_once_is_counted() {
        for (content, old, found) in [
            ("a quick fox", "dog", 0),
            ("a quick fox", "Quick", 0),
            ("", "x", 0),
            ("so so so", "so", 3),
            // Overlapping places are each one the caller could have meant.
            ("aaa", "aa", 2),
            ("ééé", "éé", 2),
        ] {
            assert_eq!(
                replace_only_occurrence(content, old, "new"),
                Err(found),
                "{old:?} in {content:?}"
            );
        }
    }

    #[test]
    fn create_takes_a_repeated_relationship_as_name_and_id() {
        let args = create_args(&[
            "--relationship",
            "blocks=a-1",
            "--relationship",
            "project=p=2",
        ])
        .expect("two links");
        assert_eq!(
            args.relationships,
            vec![
                ("blocks".to_string(), "a-1".to_string()),
                ("project".to_string(), "p=2".to_string()),
            ]
        );
    }

    #[test]
    fn create_refuses_a_relationship_without_both_parts() {
        for value in ["blocks", "=a-1", "blocks=", ""] {
            assert!(
                create_args(&["--relationship", value]).is_err(),
                "{value:?}"
            );
        }
    }

    fn edit_args(argv: &[&str]) -> Result<EditArgs, clap::Error> {
        let argv = ["nodespace", "node", "edit", "n-1"].iter().chain(argv);
        crate::Cli::try_parse_from(argv).map(|cli| match cli.command {
            crate::Command::Node {
                action: NodeAction::Edit(args),
            } => args,
            other => panic!("parsed as {other:?}"),
        })
    }

    #[test]
    fn edit_takes_text_that_begins_with_a_dash_or_removes_the_old_text() {
        let args = edit_args(&["--replace", "- [ ] ship", "--with", "- [x] ship"])
            .expect("a checklist line is text");
        assert_eq!(args.replace, "- [ ] ship");
        assert_eq!(args.with_text, "- [x] ship");
        let args = edit_args(&["--replace", " draft", "--with", "", "--version", "3"])
            .expect("empty new text removes the old");
        assert_eq!(args.with_text, "");
        assert_eq!(args.version, Some(3));
    }

    #[test]
    fn edit_refuses_empty_old_text_and_a_flag_taken_as_a_value() {
        for argv in [
            &["--replace", "", "--with", "x"][..],
            &["--replace", "x", "--with", "--version"],
            &["--replace", "x", "--with", "--version=3"],
            &["--replace", "--json", "--with", "x"],
            &["--replace", "x"],
            &["--with", "x"],
        ] {
            assert!(edit_args(argv).is_err(), "{argv:?}");
        }
        edit_args(&["--replace", "the --version flag", "--with", "`--version`"])
            .expect("a flag named inside other text is text");
    }

    fn conflict_status(header: &str) -> tonic::Status {
        let mut status = tonic::Status::aborted("Version conflict on n-1: expected 3, got 5");
        status
            .metadata_mut()
            .insert("x-version-conflict", header.parse().unwrap());
        status
    }

    fn node_holding(properties: &str) -> super::NodeData {
        super::NodeData {
            id: "n-1".into(),
            node_type: "ticket".into(),
            properties: properties.into(),
            ..Default::default()
        }
    }

    /// A daemon that predates `unset_properties` ignores it and returns the
    /// node unchanged: the command must say so instead of printing the node as
    /// if the key were gone.
    #[test]
    fn an_unset_the_daemon_ignored_is_reported() {
        let unset = vec!["area".to_string()];
        let err =
            super::ensure_unset_applied(&node_holding(r#"{"ticket":{"area":"api"}}"#), &unset)
                .unwrap_err()
                .to_string();
        assert!(err.contains("'area'") && err.contains("older"), "{err}");
        assert!(super::ensure_unset_applied(
            &node_holding(r#"{"ticket":{"severity":"high"}}"#),
            &unset
        )
        .is_ok());
        // A null left behind is not a removal.
        assert!(
            super::ensure_unset_applied(&node_holding(r#"{"ticket":{"area":null}}"#), &unset)
                .is_err()
        );
    }

    #[test]
    fn a_batch_unset_the_daemon_ignored_is_reported_for_that_node() {
        let unsets = vec![("n-1".to_string(), vec!["area".to_string()])];
        assert!(super::batch_unset_not_applied(
            &unsets,
            &[node_holding(r#"{"ticket":{"area":"api"}}"#)]
        )
        .is_some());
        assert!(super::batch_unset_not_applied(&unsets, &[node_holding("{}")]).is_none());
        assert!(super::batch_unset_not_applied(&unsets, &[]).is_none());
    }

    #[test]
    fn a_key_both_set_and_unset_is_refused() {
        let unset = vec!["area".to_string()];
        let set = vec![("area".to_string(), serde_json::json!("web"))];
        assert!(super::ensure_unset_keys_not_also_set(&unset, None, &set).is_err());
        let mut object = serde_json::Map::new();
        object.insert("area".into(), serde_json::json!("web"));
        assert!(super::ensure_unset_keys_not_also_set(&unset, Some(&object), &[]).is_err());
        assert!(super::ensure_unset_keys_not_also_set(&unset, None, &[]).is_ok());
    }

    #[test]
    fn batch_update_reads_unset_properties_per_item() {
        let items = super::parse_batch_updates(
            r#"[{"node_id":"a","unset_properties":["x","y"]},{"node_id":"b"}]"#,
        )
        .unwrap();
        assert_eq!(items[0].unset_properties, vec!["x", "y"]);
        assert!(items[1].unset_properties.is_empty());
        for bad in [r#""x""#, "[1]", r#"{"x":1}"#] {
            let input = format!(r#"[{{"node_id":"a","unset_properties":{bad}}}]"#);
            assert!(super::parse_batch_updates(&input).is_err(), "{bad}");
        }
    }

    #[test]
    fn batch_update_with_failed_items_is_an_error() {
        assert!(super::ensure_no_batch_failures(0, 2).is_ok());
        let err = super::ensure_no_batch_failures(1, 0)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1 batch update item(s) failed"), "{err}");
    }

    #[test]
    fn batch_update_rejects_a_mistyped_version() {
        for bad in [r#""3""#, "3.5", "true", "[3]"] {
            let input =
                format!(r#"[{{"node_id":"a","version":1}},{{"node_id":"b","version":{bad}}}]"#);
            let err = super::parse_batch_updates(&input).unwrap_err().to_string();
            assert!(
                err.contains("updates[1]") && err.contains("'version'"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn batch_update_rejects_mistyped_text_fields_and_unknown_keys() {
        for (input, needle) in [
            (r#"[{"node_id":"a","content":5}]"#, "'content'"),
            (r#"[{"node_id":"a","node_type":{}}]"#, "'node_type'"),
            (r#"[{"node_id":"a","Version":3}]"#, "'Version'"),
            (r#"["a"]"#, "must be a JSON object"),
        ] {
            let err = super::parse_batch_updates(input).unwrap_err().to_string();
            assert!(
                err.contains("updates[0]") && err.contains(needle),
                "{input}: {err}"
            );
        }
    }

    #[test]
    fn batch_update_accepts_valid_and_absent_or_null_fields() {
        let items = super::parse_batch_updates(
            r#"[{"node_id":"a","version":7,"content":"x","node_type":"text","properties":{"k":1}},
                {"node_id":"b","version":null},{"node_id":"c"}]"#,
        )
        .unwrap();
        assert_eq!(items[0].version, Some(7));
        assert_eq!(items[0].content.as_deref(), Some("x"));
        assert_eq!(items[0].properties.as_deref(), Some(r#"{"k":1}"#));
        assert_eq!(items[1].version, None);
        assert_eq!(items[2].version, None);
    }

    #[test]
    fn a_version_conflict_is_read_from_the_daemons_status() {
        let status =
            conflict_status(r#"{"node_id":"n-1","expected":3,"actual":5,"current_node":null}"#);
        let conflict = VersionConflict::from_status(&status).expect("a conflict");
        assert_eq!(
            conflict,
            VersionConflict {
                node_id: "n-1".into(),
                given_version: 3,
                current_version: 5,
            }
        );
        assert_eq!(
            conflict.message(),
            "Node n-1 has changed since it was read: version 3 was given and it is now at \
             version 5. Nothing was written. Read the node again before deciding what to do."
        );
    }

    #[test]
    fn only_the_node_itself_missing_is_a_missing_node() {
        let missing = tonic::Status::not_found("Not found: n-1");

        assert!(is_missing_node(&missing, "n-1"));
        assert!(!is_missing_node(&missing, "n-2"));
        assert!(!is_missing_node(
            &tonic::Status::internal("Not found: n-1"),
            "n-1"
        ));
        assert_eq!(
            missing_node_json("n-1"),
            serde_json::json!({ "error": "not_found", "node_id": "n-1" })
        );
    }

    #[test]
    fn any_other_failure_is_not_a_version_conflict() {
        // Another ABORTED, and a conflict header on another code.
        assert_eq!(
            VersionConflict::from_status(&tonic::Status::aborted("something else")),
            None
        );
        let mut other = tonic::Status::invalid_argument("bad");
        other.metadata_mut().insert(
            "x-version-conflict",
            r#"{"node_id":"n-1","expected":3,"actual":5}"#.parse().unwrap(),
        );
        assert_eq!(VersionConflict::from_status(&other), None);
        assert_eq!(
            VersionConflict::from_status(&conflict_status("not json")),
            None
        );
    }

    fn create_args(argv: &[&str]) -> Result<CreateArgs, clap::Error> {
        let argv = ["nodespace", "node", "create", "--type", "task"]
            .iter()
            .chain(argv);
        match crate::Cli::try_parse_from(argv)?.command {
            crate::Command::Node {
                action: NodeAction::Create(args),
            } => Ok(args),
            other => panic!("expected node create, got {other:?}"),
        }
    }

    #[test]
    fn the_create_note_names_the_type_only_when_it_differs() {
        assert_eq!(created_type_note("text", "text"), None);
        let note = created_type_note("text", "header").unwrap();
        assert!(
            note.contains("`header`") && note.contains("`text`"),
            "{note}"
        );
    }

    // A checklist item's content is `- [ ] ...`, so the form with a space
    // after `--content`, not only `--content=`, has to parse.
    #[test]
    fn content_may_begin_with_a_dash() {
        let created = create_args(&["--content", "- [ ] ship it", "--parent", "p-1"])
            .expect("a checklist item parses");
        assert_eq!(created.content.as_deref(), Some("- [ ] ship it"));
        assert_eq!(created.parent.as_deref(), Some("p-1"));

        let argv = [
            "nodespace",
            "node",
            "update",
            "c-1",
            "--content",
            "- [x] ship it",
            "--version",
            "3",
        ];
        match crate::Cli::try_parse_from(argv)
            .expect("a ticked item parses")
            .command
        {
            crate::Command::Node {
                action: NodeAction::Update(args),
            } => {
                assert_eq!(args.content.as_deref(), Some("- [x] ship it"));
                assert_eq!(args.version, Some(3));
            }
            other => panic!("expected node update, got {other:?}"),
        }
    }

    // Taking the next flag as the content would turn a preview into a write.
    #[test]
    fn content_that_is_only_a_flag_name_is_refused() {
        for flag in [
            "--dry-run",
            "--version",
            "--parent",
            "--version=3",
            "--parent=p-1",
        ] {
            let argv = ["nodespace", "node", "update", "c-1", "--content", flag];
            let err = crate::Cli::try_parse_from(argv).expect_err("refused");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{flag}"
            );
        }
        // What a list or a rule line starts with is still content.
        for content in [
            "---",
            "-5",
            "-- two dashes and a space",
            "--Not a flag",
            "--flag=value and more words",
        ] {
            let args = create_args(&["--content", content]).expect("content parses");
            assert_eq!(args.content.as_deref(), Some(content));
        }
    }

    #[test]
    fn a_properties_object_keeps_each_values_json_type() {
        let args = create_args(&[
            "--properties",
            r#"{"estimate":"3","points":3,"tags":["a"]}"#,
        ])
        .expect("a JSON object parses");
        assert_eq!(
            merge_properties(args.properties_json, args.properties).as_deref(),
            Some(r#"{"estimate":"3","points":3,"tags":["a"]}"#)
        );
    }

    #[test]
    fn a_property_flag_wins_over_the_same_key_in_the_object() {
        let args = create_args(&[
            "--properties",
            r#"{"priority":"low","status":"open"}"#,
            "--property",
            "priority=high",
        ])
        .expect("both forms parse together");
        assert_eq!(
            merge_properties(args.properties_json, args.properties).as_deref(),
            Some(r#"{"priority":"high","status":"open"}"#)
        );
    }

    #[test]
    fn properties_that_are_not_a_json_object_are_a_usage_error() {
        for bad in ["[1,2]", "\"text\"", "{not json"] {
            let err = create_args(&["--properties", bad]).expect_err("refused");
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{bad}");
        }
    }

    #[test]
    fn no_property_flag_sends_no_properties() {
        let args = create_args(&[]).expect("parses");
        assert_eq!(
            merge_properties(args.properties_json, args.properties),
            None
        );
    }
}
