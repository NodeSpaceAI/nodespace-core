//! Reading a node with its body and what governs it (ADR-094 §2, §4 and
//! §7): the subtree under it, the nodes its relationship paths reach, the
//! skills that apply to it, and a version of the whole read.
//!
//! The read knows no type. It follows the context paths the node's type
//! declares and the paths it is given, whatever that node is. The skills it
//! returns are derived from the node: those attached, through the skill
//! schema's `attached_to` relationship, to the node, to a saved query the
//! node currently matches, or to a node a path reached.

use crate::governance;
use crate::models::{CoreNodeType, Node, NodeReference, QueryFields, SKILL_ATTACHED_TO};
use crate::ops::path_ops::{resolve_hop, undeclared_message, HopResolution};
use crate::ops::query_ops::checked_definition;
use crate::ops::skill_ops::{self, GuidanceSchema, GuidanceSkill, SkillGuidance};
use crate::ops::OpsError;
use crate::services::{CommentCount, NodeService, QueryDefinition};
use nodespace_types::{RelationshipHop, RelationshipPath, ResolvedHop, ResolvedPath};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

/// The most paths one read is given, and the most context paths one schema
/// declares.
pub const MAX_CONTEXT_PATHS: usize = 20;

/// The most nodes one path returns. A path that reaches more is cut to the
/// first of them and says so ([`PathNodes::limit_reached`]): each returned
/// node costs a read of its children, and a caller reading context wants the
/// few nodes that govern one, not a listing.
pub const MAX_NODES_PER_PATH: usize = 50;

/// The most items one saved query run returns with their context. Each item
/// is a context read of its own.
pub const MAX_CONTEXT_ITEMS: usize = 50;

/// How many levels of a node's body a read returns when the caller names no
/// depth. A node's body is its children, so a read with less than this
/// misses the sections and checklists of a document; the cut is there so a
/// node with a deep outline under it cannot flood a caller.
pub const DEFAULT_BODY_DEPTH: usize = 10;

/// The deepest body one read returns.
pub const MAX_BODY_DEPTH: usize = 50;

/// The most body nodes one read returns. A body that holds more is cut, in
/// document order, and says so ([`NodeBody::limit_reached`]).
pub const MAX_BODY_NODES: usize = 500;

/// The shortest id prefix a read resolves to a node. A shorter one would
/// match too many ids to be worth the lookup.
pub const MIN_ID_PREFIX: usize = 8;

/// The most nodes an ambiguous id prefix lists.
const MAX_PREFIX_MATCHES: usize = 10;

/// A node to read, the paths to follow from it besides the context paths its
/// type declares, and how deep to read its body.
#[derive(Debug)]
pub struct NodeContextInput {
    /// The node's id, or a unique prefix of it at least [`MIN_ID_PREFIX`]
    /// characters long.
    pub node_id: String,
    pub paths: Vec<RelationshipPath>,
    /// How many levels of the node's children to return, up to
    /// [`MAX_BODY_DEPTH`]: 1 is its direct children, 0 none at all.
    pub body_depth: usize,
}

/// One node of a body, with the children returned under it in sibling
/// order.
#[derive(Debug, Clone)]
pub struct BodyNode {
    pub node: Node,
    pub children: Vec<BodyNode>,
}

/// The subtree under the node read: its children in sibling order, theirs
/// under them, to the depth asked for. An archived node is left out with
/// everything under it.
#[derive(Debug, Clone)]
pub struct NodeBody {
    pub children: Vec<BodyNode>,
    /// The node read and its body as markdown, each node's id and version in
    /// an HTML comment above it.
    pub markdown: String,
    /// How many nodes `children` holds, at every level.
    pub node_count: usize,
    /// Whether a returned node has children below the depth asked for.
    pub depth_reached: bool,
    /// Whether the body holds more than [`MAX_BODY_NODES`]: `children` is
    /// then the first of them in document order.
    pub limit_reached: bool,
}

/// A node as a context read returns it: its fields, and its direct checkbox
/// children in sibling order. Never its whole subtree.
#[derive(Debug, Clone)]
pub struct ContextNode {
    pub node: Node,
    pub checkboxes: Vec<Node>,
}

/// The nodes one path reaches from the node read.
#[derive(Debug, Clone)]
pub struct PathNodes {
    pub path: RelationshipPath,
    /// Each node once, in the order the walk first reached it, up to
    /// [`MAX_NODES_PER_PATH`].
    pub nodes: Vec<ContextNode>,
    /// Whether the path reaches more nodes than `nodes` holds.
    pub limit_reached: bool,
}

/// A saved query the node read currently matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedQuery {
    pub id: String,
    pub title: String,
}

/// A skill that applies to the node read, with what it was reached through.
#[derive(Debug, Clone)]
pub struct AttachedSkill {
    /// The skill as a fetch by name returns it.
    pub skill: GuidanceSkill,
    /// The ids of the returned nodes it is attached to, in the order the
    /// read returned them.
    pub attached_to: Vec<String>,
    /// The saved queries it is attached to that the node read currently
    /// matches.
    pub matched_queries: Vec<MatchedQuery>,
}

/// A set of skills, each once, and the schemas those skills are linked to
/// through `applies_to`.
#[derive(Debug, Clone, Default)]
pub struct AttachedSkills {
    pub skills: Vec<AttachedSkill>,
    pub schemas: Vec<GuidanceSchema>,
}

/// What a context read returns.
#[derive(Debug, Clone)]
pub struct NodeContext {
    pub node: ContextNode,
    /// The node's body, when a depth above 0 was asked for.
    pub body: Option<NodeBody>,
    /// One entry per path followed: the context paths the node's type
    /// declares, then the paths asked for that are not among them.
    pub paths: Vec<PathNodes>,
    /// What the node itself mentions, one hop: id, title and type of each
    /// target, never its content and never what the target mentions in turn.
    /// An archived target is not listed. Empty for the items of a saved query
    /// run, which are read without it.
    pub mentions: Vec<NodeReference>,
    /// Whether the node mentions more than `mentions` holds
    /// ([`MAX_NODES_PER_PATH`]).
    pub mentions_limit_reached: bool,
    /// How many comments are on the node and how many replies they have,
    /// never their text. Zero for the items of a saved query run, which are
    /// read without it.
    pub comments: CommentCount,
    /// The node's applicable skills: those attached to the node, to a saved
    /// query it currently matches, and to a node a path reached.
    pub attached: AttachedSkills,
    /// Changes when the node changes, when a node the read returned (its
    /// body included) changes, when the content of an applicable skill
    /// changes, and when the set or order of nodes or skills returned
    /// changes. Two reads with no such change between them carry the same
    /// version. Derived from what is stored.
    pub version: String,
}

/// The items of a saved query run, each with its context.
#[derive(Debug, Clone)]
pub struct ContextItems {
    /// One context read per item, in the order the run returned them. Each
    /// item's `attached` holds that item's applicable skills.
    pub items: Vec<NodeContext>,
    /// Every skill an item carries, and every skill attached to the query
    /// that ran, each once. `attached_to` holds the query that ran where the
    /// skill is attached to it; what a skill reaches each item through is on
    /// the item.
    pub attached: AttachedSkills,
}

/// The saved queries that have a skill attached, each ready to be asked
/// whether it matches a node.
///
/// Membership is asked per node and never stored: a node carries a queue's
/// skills for as long as it matches the queue, whoever reads it. Only these
/// queries are asked, so the cost of a read grows with the number of queues
/// that hand a skill over, not with the number of saved queries.
pub struct SkillQueries {
    queries: Vec<(MatchedQuery, QueryDefinition)>,
}

impl SkillQueries {
    /// Read every saved query a skill is attached to.
    ///
    /// A query is asked as it is stored: its type and filters, a relative
    /// date read on the day of the read, no run-time narrowing. Its sorting
    /// and limit decide what a run shows, not what the query matches, so
    /// they play no part. An archived query hands nothing over. A stored
    /// query that cannot be run (a filter naming a relationship since
    /// removed) is left out and logged: it matches nothing until it is
    /// repaired, and must not fail the read of every node.
    pub async fn load(node_service: &NodeService) -> Result<Self, OpsError> {
        let failed = |e| OpsError::Internal(format!("Failed to read the queries with skills: {e}"));
        let target_ids = node_service
            .store()
            .get_edge_target_ids(SKILL_ATTACHED_TO)
            .await
            .map_err(failed)?;
        let mut targets = node_service
            .store()
            .get_nodes_by_ids(&target_ids)
            .await
            .map_err(failed)?;

        let mut queries = Vec::new();
        for id in &target_ids {
            let Some(node) = targets.remove(id) else {
                continue;
            };
            if !governance::participates(&node)
                || !node_service
                    .type_is_a(&node.node_type, CoreNodeType::Query)
                    .await?
            {
                continue;
            }
            let definition = match QueryFields::from_properties(&node.properties) {
                Ok(fields) => {
                    checked_definition(node_service, fields.target_type, fields.filters, None, None)
                        .await
                }
                Err(e) => Err(OpsError::InvalidParams(e.to_string())),
            };
            match definition {
                Ok(definition) => queries.push((
                    MatchedQuery {
                        id: node.id,
                        title: node.content,
                    },
                    definition,
                )),
                Err(OpsError::InvalidParams(reason)) => tracing::warn!(
                    query_id = %node.id,
                    %reason,
                    "A saved query with skills attached cannot be run; no node is read as \
                     matching it"
                ),
                Err(e) => return Err(e),
            }
        }
        Ok(Self { queries })
    }

    /// The ids of the queries membership is asked of.
    pub fn query_ids(&self) -> Vec<&str> {
        self.queries
            .iter()
            .map(|(query, _)| query.id.as_str())
            .collect()
    }

    /// The queries `node` currently matches. An archived node matches none.
    pub async fn matching(
        &self,
        node_service: &NodeService,
        node: &Node,
    ) -> Result<Vec<MatchedQuery>, OpsError> {
        let mut matched = Vec::new();
        if self.queries.is_empty() || !governance::participates(node) {
            return Ok(matched);
        }
        for (query, definition) in &self.queries {
            let is_member =
                crate::ops::query_ops::definition_matches(node_service, definition, node)
                    .await
                    .map_err(|e| {
                        OpsError::Internal(format!(
                            "Failed to ask whether '{}' matches the saved query '{}': {e}",
                            node.id, query.id
                        ))
                    })?;
            if is_member {
                matched.push(query.clone());
            }
        }
        Ok(matched)
    }
}

/// Read `input.node_id` with its body and what governs it: the subtree under
/// it to `input.body_depth`, the nodes its type's context paths and
/// `input.paths` reach, its applicable skills, and the version of the read.
///
/// The id may be a prefix of at least [`MIN_ID_PREFIX`] characters that only
/// one node's id starts with; a prefix several start with is refused with
/// the nodes it matches.
///
/// A path's names are resolved from the node the walk stands on: the first
/// against the type of the node read, each later one against the types of the
/// nodes the hop before it reached. A name is refused, with an error naming
/// the path, when none of the types it is read from declares it. Where those
/// nodes are of several types, the ones whose type does not declare the name
/// lead nowhere and the rest are followed. Where the hop before reached
/// nothing, the name is checked against the type that hop declares; if it
/// declares no one type (a built-in, a relationship to any node, or a name
/// that means different relationships from different types), there is
/// nothing to check the name against and the path reaches nothing.
///
/// Archived nodes are neither reached nor walked through, and an archived
/// skill is not returned. The node asked for is read by its id, as any read
/// by id is, so an archived one is returned with the skills attached to it;
/// it matches no saved query.
pub async fn read_node_context(
    node_service: &NodeService,
    input: NodeContextInput,
) -> Result<NodeContext, OpsError> {
    check_read(&input.paths, input.body_depth)?;
    let root = find_node(node_service, &input.node_id).await?;
    let queries = SkillQueries::load(node_service).await?;
    let mut cache = ReadCache::default();
    context_of(
        node_service,
        root,
        &input.paths,
        input.body_depth,
        true,
        &queries,
        &mut cache,
    )
    .await
}

/// Read each of `nodes`, the items a saved query run returned, with its
/// context: its body to `body_depth`, its type's context paths and `paths`.
/// `query_id` is the query that ran: the skills attached to it are returned
/// whether or not an item is.
pub async fn read_node_contexts(
    node_service: &NodeService,
    nodes: Vec<Node>,
    query_id: &str,
    paths: &[RelationshipPath],
    body_depth: usize,
) -> Result<ContextItems, OpsError> {
    check_read(paths, body_depth)?;
    let queries = SkillQueries::load(node_service).await?;
    let mut cache = ReadCache::default();
    let mut attached =
        applicable_skills(node_service, &[query_id.to_string()], &[], &mut cache).await?;
    let mut items = Vec::with_capacity(nodes.len());
    for node in nodes {
        let item = context_of(
            node_service,
            node,
            paths,
            body_depth,
            false,
            &queries,
            &mut cache,
        )
        .await?;
        for skill in &item.attached.skills {
            if !attached
                .skills
                .iter()
                .any(|known| known.skill.id == skill.skill.id)
            {
                attached.skills.push(AttachedSkill {
                    skill: skill.skill.clone(),
                    attached_to: Vec::new(),
                    matched_queries: Vec::new(),
                });
            }
        }
        for schema in &item.attached.schemas {
            if !attached.schemas.iter().any(|known| known.id == schema.id) {
                attached.schemas.push(schema.clone());
            }
        }
        items.push(item);
    }
    replace_for_items(node_service, &mut attached, &items, &mut cache).await?;
    Ok(ContextItems { items, attached })
}

/// Swap, in `attached`, each skill of the query that ran for the skill that
/// replaces it within the nodes the items returned, when no item still
/// carries the replaced one. Each item's own set was swapped as it was read;
/// a skill some item still carries, read outside the replacing skill's scope,
/// stays.
async fn replace_for_items(
    node_service: &NodeService,
    attached: &mut AttachedSkills,
    items: &[NodeContext],
    cache: &mut ReadCache,
) -> Result<(), OpsError> {
    let mut returned_ids: Vec<String> = Vec::new();
    for item in items {
        let reached = std::iter::once(&item.node).chain(item.paths.iter().flat_map(|p| &p.nodes));
        for node in reached {
            if !returned_ids.contains(&node.node.id) {
                returned_ids.push(node.node.id.clone());
            }
        }
    }
    let replacements = skill_ops::replacements_within(node_service, &returned_ids).await?;
    let carried = |id: &str| {
        items
            .iter()
            .any(|item| item.attached.skills.iter().any(|s| s.skill.id == id))
    };
    let mut swaps: Vec<(usize, String)> = Vec::new();
    for (index, known) in attached.skills.iter().enumerate() {
        if let Some(replacing) = replacements.get(&known.skill.id) {
            if !carried(&known.skill.id) {
                swaps.push((index, replacing.clone()));
            }
        }
    }
    if swaps.is_empty() {
        return Ok(());
    }
    let missing: Vec<String> = swaps
        .iter()
        .map(|(_, id)| id.clone())
        .filter(|id| !attached.skills.iter().any(|s| s.skill.id == *id))
        .collect();
    let fetched = cache.guidance(node_service, missing).await?;
    for (index, replacing) in swaps.iter().rev() {
        let replaced = attached.skills.remove(*index);
        if let Some(known) = attached
            .skills
            .iter_mut()
            .find(|s| s.skill.id == *replacing)
        {
            for node_id in replaced.attached_to {
                if !known.attached_to.contains(&node_id) {
                    known.attached_to.push(node_id);
                }
            }
            continue;
        }
        if let Some(skill) = fetched.skills.iter().find(|s| s.id == *replacing) {
            attached.skills.insert(
                *index,
                AttachedSkill {
                    skill: skill.clone(),
                    ..replaced
                },
            );
        }
    }
    for schema in fetched.schemas {
        if !attached.schemas.iter().any(|known| known.id == schema.id) {
            attached.schemas.push(schema);
        }
    }
    Ok(())
}

/// Refuse a read that asks for more than one read returns.
fn check_read(paths: &[RelationshipPath], body_depth: usize) -> Result<(), OpsError> {
    if paths.len() > MAX_CONTEXT_PATHS {
        return Err(OpsError::InvalidParams(format!(
            "{} paths were given; one read follows at most {MAX_CONTEXT_PATHS}",
            paths.len()
        )));
    }
    if body_depth > MAX_BODY_DEPTH {
        return Err(OpsError::InvalidParams(format!(
            "a depth of {body_depth} was asked for; one read returns at most \
             {MAX_BODY_DEPTH} levels of a body"
        )));
    }
    Ok(())
}

/// The node `id` names: the node with that id, or else the one node whose id
/// starts with it, when it is at least [`MIN_ID_PREFIX`] characters of an id.
async fn find_node(node_service: &NodeService, id: &str) -> Result<Node, OpsError> {
    if let Some(node) = node_service.get_node(id).await? {
        return Ok(node);
    }
    let not_found = || OpsError::NotFound { id: id.to_string() };
    // The ids worth abbreviating are UUIDs: hex digits and dashes, stored in
    // lowercase.
    let is_prefix =
        id.len() >= MIN_ID_PREFIX && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if !is_prefix {
        return Err(not_found());
    }
    let prefix = id.to_ascii_lowercase();
    let ids = node_service
        .store()
        .node_ids_with_prefix(&prefix, MAX_PREFIX_MATCHES + 1)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to look up the id prefix '{id}': {e}")))?;
    match ids.as_slice() {
        [] => Err(not_found()),
        [only] => node_service.get_node(only).await?.ok_or_else(not_found),
        _ => {
            let more = ids.len() > MAX_PREFIX_MATCHES;
            let shown = &ids[..ids.len().min(MAX_PREFIX_MATCHES)];
            let nodes = node_service
                .store()
                .get_nodes_by_ids(shown)
                .await
                .map_err(|e| OpsError::Internal(format!("Failed to read the matches: {e}")))?;
            let listed: Vec<String> = shown
                .iter()
                .map(|match_id| {
                    let node = nodes.get(match_id);
                    let title = node
                        .and_then(|node| node.title.as_deref())
                        .unwrap_or("(untitled)");
                    let node_type = node.map(|node| node.node_type.as_str()).unwrap_or("?");
                    format!("{match_id} [{node_type}] {title}")
                })
                .collect();
            let count = if more {
                format!("more than {MAX_PREFIX_MATCHES}")
            } else {
                ids.len().to_string()
            };
            Err(OpsError::InvalidParams(format!(
                "the id prefix '{id}' matches {count} nodes; give more of the id:\n  {}{}",
                listed.join("\n  "),
                if more { "\n  ..." } else { "" }
            )))
        }
    }
}

/// The context of `root`: its body to `body_depth`; its type's context
/// paths and then `asked`, followed; what it mentions and its comment
/// count when `with_mentions`;
/// its applicable skills; the version.
async fn context_of(
    node_service: &NodeService,
    root: Node,
    asked: &[RelationshipPath],
    body_depth: usize,
    with_mentions: bool,
    queries: &SkillQueries,
    cache: &mut ReadCache,
) -> Result<NodeContext, OpsError> {
    let declared = cache.context_paths(node_service, &root.node_type).await?;

    let mut returned_ids = vec![root.id.clone()];
    let mut paths: Vec<PathNodes> = Vec::with_capacity(declared.len() + asked.len());
    let follow = declared
        .into_iter()
        .map(|(path, schema)| (path, Some(schema)))
        .chain(asked.iter().cloned().map(|path| (path, None)));
    for (path, declared_by) in follow {
        if paths.iter().any(|followed| followed.path == path) {
            continue;
        }
        let mut reached = match (walk(node_service, &root, &path).await, declared_by) {
            (Ok(reached), _) => reached,
            // The path was valid when the schema saved it, and a relationship
            // it names has since gone. Said with the schema to repair, since
            // the caller of a read did not write the path.
            (Err(OpsError::InvalidParams(reason)), Some(schema)) => {
                return Err(OpsError::InvalidParams(format!(
                    "the context path '{path}' that schema '{schema}' declares no longer \
                     resolves ({reason}). Remove it with update_schema's remove_context_paths, \
                     or declare the relationship again."
                )));
            }
            (Err(e), _) => return Err(e),
        };
        let limit_reached = reached.len() > MAX_NODES_PER_PATH;
        reached.truncate(MAX_NODES_PER_PATH);
        let mut nodes = Vec::with_capacity(reached.len());
        for node in reached {
            if !returned_ids.contains(&node.id) {
                returned_ids.push(node.id.clone());
            }
            nodes.push(context_node(node_service, node).await?);
        }
        paths.push(PathNodes {
            path,
            nodes,
            limit_reached,
        });
    }

    let (mentions, mentions_limit_reached, comments) = if with_mentions {
        let (mentions, limit_reached) = mentioned_by(node_service, &root.id).await?;
        (
            mentions,
            limit_reached,
            node_service.count_comments(&root.id).await?,
        )
    } else {
        (Vec::new(), false, CommentCount::default())
    };
    let matched = queries.matching(node_service, &root).await?;
    let attached = applicable_skills(node_service, &returned_ids, &matched, cache).await?;
    let body = if body_depth == 0 {
        None
    } else {
        Some(read_body(node_service, &root, body_depth).await?)
    };
    let node = context_node(node_service, root).await?;
    let version = context_version(
        &node,
        body.as_ref(),
        &paths,
        &mentions,
        mentions_limit_reached,
        comments,
        &attached,
    );
    Ok(NodeContext {
        node,
        body,
        paths,
        mentions,
        mentions_limit_reached,
        comments,
        attached,
        version,
    })
}

/// The version of a read: a digest of the id and version of every node it
/// returned, of the shape of its body, of what each path reached, of its
/// comment count, and of every skill and schema it returned with what the
/// skill was reached through.
///
/// A skill is digested by what it hands over, not by its node's version: its
/// procedure is its child subtree, and an edit there leaves the skill node's
/// own version as it was.
fn context_version(
    node: &ContextNode,
    body: Option<&NodeBody>,
    paths: &[PathNodes],
    mentions: &[NodeReference],
    mentions_limit_reached: bool,
    comments: CommentCount,
    attached: &AttachedSkills,
) -> String {
    let mut hasher = Sha256::new();
    // Each part is length-prefixed, so no two different reads share a byte
    // stream.
    let mut part = |text: &str| {
        hasher.update((text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    };
    let node_parts = |part: &mut dyn FnMut(&str), node: &ContextNode| {
        part(&node.node.id);
        part(&node.node.version.to_string());
        part(&node.checkboxes.len().to_string());
        for checkbox in &node.checkboxes {
            part(&checkbox.id);
            part(&checkbox.version.to_string());
        }
    };

    node_parts(&mut part, node);
    match body {
        None => part("no body"),
        Some(body) => {
            part("body");
            part(if body.depth_reached {
                "deeper"
            } else {
                "whole"
            });
            part(if body.limit_reached { "more" } else { "all" });
            // Pre-order, each node with its count of children, so a move
            // or a reorder changes the digest as an edit does.
            part(&body.children.len().to_string());
            let mut stack: Vec<&BodyNode> = body.children.iter().rev().collect();
            while let Some(child) = stack.pop() {
                part(&child.node.id);
                part(&child.node.version.to_string());
                part(&child.children.len().to_string());
                stack.extend(child.children.iter().rev());
            }
        }
    }
    part(&paths.len().to_string());
    for reached in paths {
        part(&reached.path.to_string());
        part(if reached.limit_reached { "more" } else { "all" });
        part(&reached.nodes.len().to_string());
        for node in &reached.nodes {
            node_parts(&mut part, node);
        }
    }
    part(&mentions.len().to_string());
    part(if mentions_limit_reached {
        "more"
    } else {
        "all"
    });
    for mention in mentions {
        part(&mention.id);
        part(mention.title.as_deref().unwrap_or_default());
        part(&mention.node_type);
    }
    part(&comments.comments.to_string());
    part(&comments.replies.to_string());
    part(&attached.skills.len().to_string());
    for attached in &attached.skills {
        let skill = &attached.skill;
        part(&skill.id);
        part(&skill.name);
        part(&skill.use_for);
        part(&skill.instructions);
        part(&skill.tool_commands.len().to_string());
        for command in &skill.tool_commands {
            part(&command.tool);
            part(&command.command);
        }
        part(&attached.attached_to.len().to_string());
        for node_id in &attached.attached_to {
            part(node_id);
        }
        part(&attached.matched_queries.len().to_string());
        for query in &attached.matched_queries {
            part(&query.id);
            part(&query.title);
        }
    }
    part(&attached.schemas.len().to_string());
    for schema in &attached.schemas {
        part(&schema.id);
        part(&schema.name);
        part(&schema.definition.to_string());
    }
    let digest = format!("{:x}", hasher.finalize());
    digest[..16].to_string()
}

/// The skills attached to any of `node_ids` through `attached_to`, each once,
/// in the order first met, with the nodes of `node_ids` it is attached to.
///
/// An archived skill is not returned, and neither is the source of an
/// `attached_to` edge that is not a skill.
pub async fn attached_skills(
    node_service: &NodeService,
    node_ids: &[String],
) -> Result<AttachedSkills, OpsError> {
    applicable_skills(node_service, node_ids, &[], &mut ReadCache::default()).await
}

/// The skills attached to any of `returned_ids`, the nodes a read returned,
/// or to any of `matched`, the saved queries the node read matches. Each
/// skill once, with every node and query it was reached through.
///
/// The node read is first among `returned_ids`. Its own skills come first,
/// then those of the queries it matches, then those of the nodes its paths
/// reached.
async fn applicable_skills(
    node_service: &NodeService,
    returned_ids: &[String],
    matched: &[MatchedQuery],
    cache: &mut ReadCache,
) -> Result<AttachedSkills, OpsError> {
    let mut target_ids: Vec<String> = returned_ids.to_vec();
    for query in matched {
        if !target_ids.contains(&query.id) {
            target_ids.push(query.id.clone());
        }
    }
    let by_target = node_service
        .store()
        .get_edge_sources_by_target(&target_ids, SKILL_ATTACHED_TO)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to read attached skills: {e}")))?;

    struct Reached {
        skill_id: String,
        attached_to: Vec<String>,
        matched_queries: Vec<MatchedQuery>,
    }
    let mut order: Vec<Reached> = Vec::new();
    let mut reach = |skill_id: &String, node_id: Option<&String>, query: Option<&MatchedQuery>| {
        let index = match order.iter().position(|known| known.skill_id == *skill_id) {
            Some(index) => index,
            None => {
                order.push(Reached {
                    skill_id: skill_id.clone(),
                    attached_to: Vec::new(),
                    matched_queries: Vec::new(),
                });
                order.len() - 1
            }
        };
        let entry = &mut order[index];
        if let Some(node_id) = node_id {
            if !entry.attached_to.contains(node_id) {
                entry.attached_to.push(node_id.clone());
            }
        }
        if let Some(query) = query {
            if !entry.matched_queries.contains(query) {
                entry.matched_queries.push(query.clone());
            }
        }
    };
    let skills_of = |id: &String| by_target.get(id).into_iter().flatten();
    let (own, reached) = returned_ids.split_at(returned_ids.len().min(1));
    for node_id in own {
        for skill_id in skills_of(node_id) {
            reach(skill_id, Some(node_id), None);
        }
    }
    for query in matched {
        for skill_id in skills_of(&query.id) {
            reach(skill_id, None, Some(query));
        }
    }
    for node_id in reached {
        for skill_id in skills_of(node_id) {
            reach(skill_id, Some(node_id), None);
        }
    }
    if order.is_empty() {
        return Ok(AttachedSkills::default());
    }

    // A skill replaced within a node the read returned is handed over as the
    // skill that replaces it, reached through what reached it.
    let replacements = skill_ops::replacements_within(node_service, returned_ids).await?;
    if !replacements.is_empty() {
        let mut swapped: Vec<Reached> = Vec::with_capacity(order.len());
        for mut known in order {
            if let Some(replacing) = replacements.get(&known.skill_id) {
                known.skill_id = replacing.clone();
            }
            match swapped
                .iter_mut()
                .find(|seen| seen.skill_id == known.skill_id)
            {
                Some(seen) => {
                    for node_id in known.attached_to {
                        if !seen.attached_to.contains(&node_id) {
                            seen.attached_to.push(node_id);
                        }
                    }
                    for query in known.matched_queries {
                        if !seen.matched_queries.contains(&query) {
                            seen.matched_queries.push(query);
                        }
                    }
                }
                None => swapped.push(known),
            }
        }
        order = swapped;
    }

    let skill_ids: Vec<String> = order.iter().map(|known| known.skill_id.clone()).collect();
    let guidance = cache.guidance(node_service, skill_ids).await?;
    let skills = guidance
        .skills
        .into_iter()
        .map(|skill| {
            let (attached_to, matched_queries) = order
                .iter()
                .find(|known| known.skill_id == skill.id)
                .map(|known| (known.attached_to.clone(), known.matched_queries.clone()))
                .unwrap_or_default();
            AttachedSkill {
                skill,
                attached_to,
                matched_queries,
            }
        })
        .collect();
    Ok(AttachedSkills {
        skills,
        schemas: guidance.schemas,
    })
}

/// What the items of one call share, read once: the context paths of each
/// type, and each set of skills as it is handed over. The items of a queue
/// are mostly of one type and carry the same procedure, so a run with context
/// renders that procedure once and not once per item.
///
/// It lives for one call and is never kept: every call reads what is stored.
#[derive(Default)]
struct ReadCache {
    context_paths: HashMap<String, Vec<(RelationshipPath, String)>>,
    guidance: HashMap<Vec<String>, SkillGuidance>,
}

impl ReadCache {
    async fn context_paths(
        &mut self,
        node_service: &NodeService,
        node_type: &str,
    ) -> Result<Vec<(RelationshipPath, String)>, OpsError> {
        if let Some(known) = self.context_paths.get(node_type) {
            return Ok(known.clone());
        }
        let paths = node_service.resolve_context_paths(node_type).await?;
        self.context_paths
            .insert(node_type.to_string(), paths.clone());
        Ok(paths)
    }

    /// The skills among `skill_ids`, in that order, as a fetch by name
    /// returns them, with their schemas. An id that is archived, or is not a
    /// skill, is left out.
    async fn guidance(
        &mut self,
        node_service: &NodeService,
        skill_ids: Vec<String>,
    ) -> Result<SkillGuidance, OpsError> {
        if let Some(known) = self.guidance.get(&skill_ids) {
            return Ok(known.clone());
        }
        let mut loaded = node_service
            .store()
            .get_nodes_by_ids(&skill_ids)
            .await
            .map_err(|e| OpsError::Internal(format!("Failed to read attached skills: {e}")))?;

        let mut skill_nodes = Vec::with_capacity(skill_ids.len());
        for skill_id in &skill_ids {
            let Some(node) = loaded.remove(skill_id) else {
                continue;
            };
            if governance::participates(&node)
                && node_service
                    .type_is_a(&node.node_type, CoreNodeType::Skill)
                    .await?
            {
                skill_nodes.push(node);
            }
        }
        let guidance = skill_ops::fetch_skills(node_service, &skill_nodes).await?;
        self.guidance.insert(skill_ids, guidance.clone());
        Ok(guidance)
    }
}

/// What `node_id` mentions, one hop: each target as id, title and type,
/// sorted by title (none first) and then id, up to [`MAX_NODES_PER_PATH`] of
/// them; and whether there are more. An archived target is not listed. The
/// targets are not read further. The sort is applied before the cut, so which
/// targets are kept does not depend on the order the store returns them in.
async fn mentioned_by(
    node_service: &NodeService,
    node_id: &str,
) -> Result<(Vec<NodeReference>, bool), OpsError> {
    let ids = node_service
        .store()
        .get_outgoing_mentions(node_id)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to read mentions: {e}")))?;
    let targets = node_service
        .store()
        .get_nodes_by_ids(&ids)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to read mentioned nodes: {e}")))?;
    let mut mentions: Vec<NodeReference> = targets
        .values()
        .filter(|target| governance::participates(target))
        .map(|target| NodeReference {
            id: target.id.clone(),
            title: target.title.clone(),
            node_type: target.node_type.clone(),
        })
        .collect();
    mentions.sort_by(|a, b| (&a.title, &a.id).cmp(&(&b.title, &b.id)));
    let limit_reached = mentions.len() > MAX_NODES_PER_PATH;
    mentions.truncate(MAX_NODES_PER_PATH);
    Ok((mentions, limit_reached))
}

/// The body of `root` to `depth` levels: its children in sibling order and
/// theirs under them, at most [`MAX_BODY_NODES`] in document order, with an
/// archived node left out along with everything under it.
async fn read_body(
    node_service: &NodeService,
    root: &Node,
    depth: usize,
) -> Result<NodeBody, OpsError> {
    // One level more than is kept, so the walk can tell a body that goes
    // deeper than the read from one that ends at it.
    let (_, node_map, adjacency) = node_service
        .get_subtree_data_to_depth(&root.id, depth + 1)
        .await
        .map_err(|e| {
            OpsError::Internal(format!("Failed to read the body of '{}': {e}", root.id))
        })?;
    let mut walk = BodyWalk {
        node_map: &node_map,
        adjacency: &adjacency,
        depth,
        count: 0,
        depth_reached: false,
        limit_reached: false,
        kept: HashMap::new(),
    };
    let children = walk.children_of(&root.id, 1);
    let (markdown, _) = crate::markdown::render_subtree_markdown(
        root,
        &node_map,
        &walk.kept,
        true,
        usize::MAX,
        true,
    );
    Ok(NodeBody {
        children,
        markdown,
        node_count: walk.count,
        depth_reached: walk.depth_reached,
        limit_reached: walk.limit_reached,
    })
}

/// A walk down a subtree already read, keeping what one read returns.
struct BodyWalk<'a> {
    node_map: &'a HashMap<String, Node>,
    adjacency: &'a HashMap<String, Vec<String>>,
    depth: usize,
    count: usize,
    depth_reached: bool,
    limit_reached: bool,
    /// The children kept under each parent, in sibling order: what the
    /// markdown is rendered from.
    kept: HashMap<String, Vec<String>>,
}

impl BodyWalk<'_> {
    /// The children of `parent_id` that participate, `level` levels below
    /// the node read, each with its own kept children.
    fn children_of(&mut self, parent_id: &str, level: usize) -> Vec<BodyNode> {
        let mut children = Vec::new();
        for id in self.adjacency.get(parent_id).into_iter().flatten() {
            let Some(node) = self.node_map.get(id) else {
                continue;
            };
            if !governance::participates(node) {
                continue;
            }
            if level > self.depth {
                self.depth_reached = true;
                break;
            }
            if self.count >= MAX_BODY_NODES {
                self.limit_reached = true;
                break;
            }
            self.count += 1;
            self.kept
                .entry(parent_id.to_string())
                .or_default()
                .push(id.clone());
            let grandchildren = self.children_of(id, level + 1);
            children.push(BodyNode {
                node: node.clone(),
                children: grandchildren,
            });
        }
        children
    }
}

/// `node` with its direct checkbox children.
async fn context_node(node_service: &NodeService, node: Node) -> Result<ContextNode, OpsError> {
    let mut checkboxes = Vec::new();
    for child in node_service.get_children(&node.id).await? {
        if governance::participates(&child)
            && node_service
                .type_is_a(&child.node_type, CoreNodeType::Checkbox)
                .await?
        {
            checkboxes.push(child);
        }
    }
    Ok(ContextNode { node, checkboxes })
}

/// The nodes `path` reaches from `root`, each once, in the order first
/// reached.
///
/// Walked a hop at a time, so each name is resolved against the nodes the
/// walk is standing on: a hop that follows a relationship with no declared
/// target type is resolved once the nodes it reached are known. Each hop is
/// one statement per type of node it leaves from.
async fn walk(
    node_service: &NodeService,
    root: &Node,
    path: &RelationshipPath,
) -> Result<Vec<Node>, OpsError> {
    if path.is_empty() {
        return Err(OpsError::InvalidParams(
            "a path needs at least one relationship name".to_string(),
        ));
    }

    let mut frontier = vec![root.clone()];
    // The type the schemas say the walk stands on, where they say one. It
    // checks a name when the hop before it reached nothing.
    let mut declared_type = Some(root.node_type.clone());

    for hop in path.hops() {
        let mut types: Vec<String> = Vec::new();
        for node in &frontier {
            if !types.contains(&node.node_type) {
                types.push(node.node_type.clone());
            }
        }
        if types.is_empty() {
            match &declared_type {
                Some(declared) => types.push(declared.clone()),
                // Nothing to stand on and no declared type to read the
                // name from: there is nothing to check it against, and
                // nothing it could reach.
                None => return Ok(Vec::new()),
            }
        }

        let mut resolved: Vec<(String, ResolvedHop)> = Vec::new();
        let mut undeclared_for = None;
        for node_type in &types {
            match resolve_from(node_service, node_type, hop, path).await? {
                Some(hop) => resolved.push((node_type.clone(), hop)),
                None => undeclared_for = Some(node_type.clone()),
            }
        }
        if resolved.is_empty() {
            // `types` is not empty, so some type refused the name.
            let node_type = undeclared_for.unwrap_or_default();
            let message = undeclared_message(node_service, &node_type, &hop.name).await?;
            return Err(OpsError::InvalidParams(format!("path '{path}': {message}")));
        }

        let far_types: HashSet<Option<&str>> = resolved
            .iter()
            .map(|(_, hop)| hop.far_type.as_deref())
            .collect();
        declared_type = match far_types.into_iter().collect::<Vec<_>>().as_slice() {
            [Some(only)] => Some(only.to_string()),
            _ => None,
        };

        let mut next: Vec<Node> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for (node_type, hop) in resolved {
            let start_ids: Vec<String> = frontier
                .iter()
                .filter(|node| node.node_type == node_type)
                .map(|node| node.id.clone())
                .collect();
            if start_ids.is_empty() {
                continue;
            }
            let step = ResolvedPath { hops: vec![hop] };
            let reach = node_service
                .store()
                .resolve_relationship_path(&start_ids, &step, false)
                .await
                .map_err(|e| OpsError::Internal(format!("Failed to walk path '{path}': {e}")))?;
            for start_id in &start_ids {
                for node in reach.at(0, start_id) {
                    if seen.insert(node.id.clone()) {
                        next.push(node.clone());
                    }
                }
            }
        }
        frontier = next;
    }
    Ok(frontier)
}

/// What `hop` resolves to from `node_type`: `None` when the type declares no
/// such relationship in either direction.
async fn resolve_from(
    node_service: &NodeService,
    node_type: &str,
    hop: &RelationshipHop,
    path: &RelationshipPath,
) -> Result<Option<ResolvedHop>, OpsError> {
    match resolve_hop(node_service, Some(node_type), hop)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to resolve path '{path}': {e}")))?
    {
        HopResolution::Resolved(resolved) => Ok(Some(resolved)),
        HopResolution::Undeclared | HopResolution::TypeUnknown => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str) -> Node {
        let mut node = Node::new("text".to_string(), id.to_string(), serde_json::json!({}));
        node.id = id.to_string();
        node.version = 1;
        node
    }

    fn leaf(id: &str) -> BodyNode {
        BodyNode {
            node: node(id),
            children: Vec::new(),
        }
    }

    fn version_of(children: Vec<BodyNode>) -> String {
        let read = ContextNode {
            node: node("root"),
            checkboxes: Vec::new(),
        };
        let body = NodeBody {
            children,
            markdown: String::new(),
            node_count: 3,
            depth_reached: false,
            limit_reached: false,
        };
        context_version(
            &read,
            Some(&body),
            &[],
            &[],
            false,
            CommentCount::default(),
            &AttachedSkills::default(),
        )
    }

    /// The same nodes at the same versions in another shape are another
    /// read: a move or a reorder that left every version as it was still
    /// changes the digest.
    #[test]
    fn the_version_covers_the_body_shape_and_not_only_its_nodes() {
        let nested = version_of(vec![BodyNode {
            node: node("a"),
            children: vec![leaf("b"), leaf("c")],
        }]);
        let moved = version_of(vec![
            BodyNode {
                node: node("a"),
                children: vec![leaf("b")],
            },
            leaf("c"),
        ]);
        // The same nodes in the same order, and two at the top as in
        // `moved`: only the nesting differs.
        let regrouped = version_of(vec![
            leaf("a"),
            BodyNode {
                node: node("b"),
                children: vec![leaf("c")],
            },
        ]);
        let flat = version_of(vec![leaf("a"), leaf("b"), leaf("c")]);
        let reordered = version_of(vec![BodyNode {
            node: node("a"),
            children: vec![leaf("c"), leaf("b")],
        }]);

        assert_ne!(nested, moved);
        assert_ne!(nested, flat);
        assert_ne!(moved, flat);
        assert_ne!(moved, regrouped);
        assert_ne!(nested, reordered);
        assert_eq!(
            nested,
            version_of(vec![BodyNode {
                node: node("a"),
                children: vec![leaf("b"), leaf("c")],
            }])
        );
    }
}
