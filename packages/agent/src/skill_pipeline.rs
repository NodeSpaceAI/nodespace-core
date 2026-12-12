//! The seeded skills and tools.
//!
//! A built-in skill is one Markdown file under `seeds/skills/`: YAML front
//! matter that holds every field of the seed that is data, then the skill's
//! guidance. [`skill_seeds`] reads every file there (the build lists them, so a
//! skill is added or removed by its file alone), checks each against the code it
//! names and returns them in file name order. [`seed_skill_nodes`] turns them
//! into [`NodeTemplate`]s; use
//! [`nodespace_core::markdown::prepare_nodes_from_template`] to expand one
//! into the nodes `NodeService::seed_nodes_from_templates` reconciles.
//!
//! The front matter's keys:
//!
//! - `id` (required): the skill node's fixed id, its identity across versions.
//! - `title` (required): its name, embedded for retrieval with `use_for`.
//! - `use_for` (required): what the skill is for, the text retrieval ranks it
//!   by. Only words for what the skill DOES: an embedding has no negation.
//! - `not_for`: what it is not for, scored against a request separately.
//! - `tools` (required): the tools a turn that selects it may call, each a
//!   [`crate::local_agent::tools::Tool`] by name.
//! - `max_iterations` (required): its ReAct iteration budget, which external
//!   agents read and the local agent does not.
//! - `role` (required): `tool` or `procedure`, the lane skill search ranks it
//!   in (ADR-038). The workflow procedures are `procedure`.
//! - `applies_to`: the core types it is about, by type name: each gets an
//!   `applies_to` link from the skill ([`link_seeded_skills`]). None for a
//!   skill that is generic across every type, which takes skill search's
//!   unlinked fallback.
//! - `offered_for`: the types among `applies_to` whose link carries the
//!   `offered` mark: a request that brings one into play offers the skill even
//!   when its own text does not match the request
//!   (nodespace://915b668f-932b-488b-bb2f-9f37a2b910f7). The spec "Types bring
//!   their marked skills" lists which shipped links are marked.
//! - `attached_to`: the saved queries it is handed over with, by title: each
//!   gets an `attached_to` link from the skill. A procedure names the saved
//!   queries that are its queues (ADR-094 §3).
//!
//! A name that does not resolve (a tool, a type or a saved query), a key the
//! list above does not have, a missing required key, and an id or title two
//! files share each fail [`read_skill_seeds`], naming the file, so a mistake
//! fails a test and never seeds a wrong link. YAML comments in the front
//! matter hold why a value is what it is, such as what a `use_for` wording was
//! measured against; they are not seeded.
//!
//! The procedures of the spec, issue and decision model (ADR-092 §8) link to
//! the types their steps read and write, so a turn routed to one alone is held
//! to them. That includes the content types a step writes beneath a record: a
//! criterion or checklist item is a `checkbox`, and evidence, a review note and
//! a decision's body are `text`. Their bodies name no tool: every step that has
//! to say how it is done is a rule with a form for each reader, and the steps
//! over saved queries and context reads are rules for the same reason. Where
//! each `use_for` ranks, and which neighbour it sits closest to, is recorded in
//! `tests/golden/skill_retrieval/current.tsv`.
//!
//! A skill body is read by two audiences: the in-app local agent, and an
//! agent outside the app that fetches it with `nodespace skill find`. The
//! body states its procedure in words both can follow, opens with that
//! procedure rather than a heading, and includes a rule by id wherever a step
//! has to name how it is done: `<!-- include: find-then-act -->`. A rule's
//! text lives in `seeds/rules/` (see [`crate::skill_rules`]), once per
//! audience, so the local agent reads a tool name where the outside agent
//! reads a CLI command, and two skills that carry the same rule cannot drift
//! apart.
//!
//! Skill discovery is LLM-orchestrated through the `search_skills` tool
//! exposed by [`crate::local_agent::tools`]; nothing here routes a turn.
//!
//! Tool nodes (`tool-native`) bridge graph storage to deterministic Rust
//! handlers. Tools stay defined in Rust, each bound to a handler with a typed
//! parameter schema; [`seed_tool_nodes`] seeds one node per
//! [`crate::local_agent::tools::Tool`], under that tool's fixed id.

use crate::local_agent::tools::Tool;
use crate::skill_rules::{resolve_includes, RuleForm};
use nodespace_core::markdown::{NodeTemplate, SeedTier};
use nodespace_core::models::{
    CoreNodeType, SkillFields, SkillRole, SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED,
};
use nodespace_core::services::query_service::core_queries::{core_query_templates, CORE_QUERY_IDS};
use nodespace_core::services::{NodeService, NodeServiceError, ShippedLinks};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::LazyLock;

/// The Play Authoring skill's fixed id. A chat opened to edit a play pins it
/// (ADR-090 §3).
pub const PLAY_AUTHORING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0c";

/// The Implementing an Issue skill's fixed id: the procedure of the "Ready
/// issues" queue.
pub const IMPLEMENTING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c10";

/// The Reviewing an Issue skill's fixed id: the procedure of the "Awaiting
/// review" queue.
pub const REVIEWING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c11";

/// The Addressing Review Findings skill's fixed id: the procedure of the
/// "Changes requested" queue.
pub const ADDRESSING_REVIEW_FINDINGS_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1a";

/// The Asking the User skill's fixed id: the procedures that write a spec and
/// its issues name it.
pub const ASKING_THE_USER_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c15";

/// The Explaining skill's fixed id: Asking the User names it.
pub const EXPLAINING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c16";

/// The Creating an Issue skill's fixed id: the procedure for an issue
/// created outside a spec.
pub const CREATING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c17";

/// The Editing an Issue skill's fixed id: the procedure for changing an
/// issue that is already filed.
pub const EDITING_AN_ISSUE_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c22";

/// The Answering a Question skill's fixed id: the procedure for a question
/// put to the user.
pub const ANSWERING_A_QUESTION_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c18";

/// The Building and Changing a View skill's fixed id. A chat opened on a saved
/// query pins it (ADR-100 §6).
pub const QUERY_BUILDING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c19";

/// The Understanding and Changing a Type skill's fixed id. A chat opened on a
/// schema pins it (ADR-100 §5).
pub const SCHEMA_CHANGING_SKILL_ID: &str = "3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c1b";

/// One built-in skill, as its file declares it. The module documentation
/// describes each field's front matter key.
#[derive(Debug, Clone, Copy)]
pub struct SkillSeed {
    /// The file under `seeds/skills/` the skill is read from.
    pub file: &'static str,
    /// The skill node's fixed id.
    pub id: &'static str,
    /// The skill's name, embedded for retrieval with its `use_for`.
    pub title: &'static str,
    /// What the skill is for.
    pub use_for: &'static str,
    /// Tools a turn that selects this skill may call.
    pub tools: &'static [&'static str],
    /// ReAct iteration budget for the skill.
    pub max_iterations: u32,
    /// What the skill is not for, scored against the query separately.
    pub not_for: Option<&'static str>,
    /// The schemas the skill is about, by id (a core type's id is its name).
    pub applies_to: &'static [&'static str],
    /// The schemas, among [`Self::applies_to`], whose link carries the
    /// `offered` mark.
    pub offered_for: &'static [&'static str],
    /// The saved queries the skill is handed over with, by id.
    pub attached_to: &'static [&'static str],
    /// The lane skill search ranks the skill in (ADR-038).
    pub role: SkillRole,
    /// The guidance, as plain Markdown with rule includes: the file after its
    /// front matter.
    pub body: &'static str,
}

impl SkillSeed {
    /// The seed this skill installs, with its rule includes resolved for the
    /// local agent.
    pub fn template(&self) -> NodeTemplate {
        let mut skill =
            SkillFields::new(self.use_for, self.tools, self.max_iterations).with_role(self.role);
        if let Some(not_for) = self.not_for {
            skill = skill.with_not_for(not_for);
        }
        NodeTemplate::skill(
            self.id,
            self.title,
            skill,
            resolve_includes(self.body, RuleForm::Agent),
        )
    }

    /// The same guidance for an agent outside the app, which drives NodeSpace
    /// through the CLI: every rule include resolved to its shipped-skill
    /// form. The body's own prose names no tool, so it reads the same to both
    /// audiences.
    pub fn external_body(&self) -> String {
        resolve_includes(self.body, RuleForm::SkillMd)
    }
}

// Every file under `seeds/skills/`, as `SKILL_FILES`: written by build.rs.
include!(concat!(env!("OUT_DIR"), "/skill_files.rs"));

/// A skill file's front matter, as written. Names are resolved and checked
/// by [`read_skill_file`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontMatter {
    id: String,
    title: String,
    use_for: String,
    #[serde(default)]
    not_for: Option<String>,
    tools: Vec<String>,
    max_iterations: u32,
    role: SkillRole,
    #[serde(default)]
    applies_to: Vec<String>,
    #[serde(default)]
    offered_for: Vec<String>,
    #[serde(default)]
    attached_to: Vec<String>,
}

/// The built-in skills, read from their files once, in file name order.
///
/// # Panics
///
/// When a shipped file does not read: [`read_skill_seeds`] says why. A test
/// reads every file, so a build whose files do not read fails its tests first.
pub fn skill_seeds() -> &'static [SkillSeed] {
    static SEEDS: LazyLock<Vec<SkillSeed>> = LazyLock::new(|| {
        read_skill_seeds(SKILL_FILES).unwrap_or_else(|errors| {
            panic!(
                "the built-in skill files do not read:\n{}",
                errors.join("\n")
            )
        })
    });
    &SEEDS
}

/// Read skill files, each a file name and its text, into seeds. Every problem
/// is returned, each naming its file: front matter that is missing or does not
/// parse, a missing required key or one that is not known, a tool, type or
/// saved query that does not exist, an `offered_for` type the skill does not
/// apply to, and an id or title two files share.
///
/// What a seed holds lives as long as the process, as the built-in skills do:
/// its strings are leaked once, when it is read.
pub fn read_skill_seeds(
    files: &[(&'static str, &'static str)],
) -> Result<Vec<SkillSeed>, Vec<String>> {
    let mut errors = Vec::new();
    let mut seeds: Vec<SkillSeed> = Vec::new();
    for &(file, text) in files {
        match read_skill_file(file, text) {
            Ok(seed) => {
                if let Some(other) = seeds.iter().find(|s| s.id == seed.id) {
                    errors.push(format!("{file}: id {} is also {}'s", seed.id, other.file));
                }
                if let Some(other) = seeds.iter().find(|s| s.title == seed.title) {
                    errors.push(format!(
                        "{file}: title {:?} is also {}'s",
                        seed.title, other.file
                    ));
                }
                seeds.push(seed);
            }
            Err(e) => errors.push(format!("{file}: {e}")),
        }
    }
    if errors.is_empty() {
        Ok(seeds)
    } else {
        Err(errors)
    }
}

/// Read one skill file: its front matter, between a `---` first line and the
/// next `---` line, and its body, everything after.
fn read_skill_file(file: &'static str, text: &'static str) -> Result<SkillSeed, String> {
    let mut lines = text.split_inclusive('\n');
    if lines.next().map(str::trim_end) != Some("---") {
        return Err("does not open with a `---` front matter line".to_string());
    }
    let start = text.find('\n').map_or(text.len(), |i| i + 1);
    let mut offset = start;
    let mut close = None;
    for line in lines {
        if line.trim_end() == "---" {
            close = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (yaml_end, body_start) = close.ok_or("its front matter has no closing `---` line")?;
    let front: FrontMatter = serde_yaml_ng::from_str(&text[start..yaml_end])
        .map_err(|e| format!("front matter: {e}"))?;

    let tools = front
        .tools
        .iter()
        .map(|name| {
            Tool::ALL
                .iter()
                .map(|tool| tool.name())
                .find(|tool| tool == name)
                .ok_or_else(|| format!("`tools` names `{name}`, which is not a tool"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let applies_to = front
        .applies_to
        .iter()
        .map(|name| {
            CoreNodeType::from_id(name)
                .map(CoreNodeType::as_str)
                .ok_or_else(|| format!("`applies_to` names `{name}`, which is not a core type"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let offered_for = front
        .offered_for
        .iter()
        .map(|name| {
            applies_to
                .iter()
                .find(|ty| *ty == name)
                .copied()
                .ok_or_else(|| format!("`offered_for` names `{name}`, which `applies_to` does not"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let queries = core_query_templates();
    let attached_to = front
        .attached_to
        .iter()
        .map(|title| {
            queries
                .iter()
                .find(|query| &query.title == title)
                .and_then(|query| CORE_QUERY_IDS.iter().find(|id| **id == query.id))
                .copied()
                .ok_or_else(|| {
                    format!("`attached_to` names `{title}`, which is not a saved query that ships")
                })
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(SkillSeed {
        file,
        id: front.id.leak(),
        title: front.title.leak(),
        use_for: front.use_for.leak(),
        tools: tools.leak(),
        max_iterations: front.max_iterations,
        not_for: front.not_for.map(|text| &*text.leak()),
        applies_to: applies_to.leak(),
        offered_for: offered_for.leak(),
        attached_to: attached_to.leak(),
        role: front.role,
        body: &text[body_start..],
    })
}

/// `SCHEMA_RULES` entries deliberately NOT included in the Schema Creation
/// skill's body — the in-app agent prompt — with the reason recorded inline.
///
/// A rule can be registered in [`crate::skill_rules::SCHEMA_RULES`] and
/// rendered into the shipped `SKILL.md` prose without ever reaching this
/// function, meaning the in-app local agent never sees it even though the
/// external shell agent does. That happened once for real (`DELETE_A_SCHEMA`
/// during review of the PR that added it) before anything caught it.
///
/// `schema_rules_are_wired_or_explicitly_excluded` (below) checks every
/// `SCHEMA_RULES` entry against the Schema Creation skill's body and
/// requires each miss to be named here. A hand-maintained exclusion list is
/// itself a drift source, but the alternative already produced a shipped
/// defect: an omission from this list is visible in review, where an
/// omission from the body alone was not.
///
/// All five entries below are field/enum **shape** rules that ADR-064 says
/// belong on `create_schema`'s own tool-schema descriptions
/// (`local_agent/tools.rs`) instead of the prompt, to stop the schema and the
/// prompt from being two independently-maintained copies of the same rule
/// (the `coreValues`/`core_values` casing contradiction ADR-064 records is
/// exactly that drift). The model reads the tool schema immediately before
/// calling `create_schema`, so shape rules belong there rather than in prose
/// interpolated earlier in the prompt. All five now have that tool-schema
/// coverage: `enum-edge-fields`'s content (coreValues, closed vocabulary,
/// reserved relationship names) lives on the `edgeFields` property of
/// `relationships` items in both `def_create_schema()` and
/// `def_update_schema()`.
#[cfg(test)]
const SCHEMA_RULES_NOT_IN_PROMPT: &[&str] = &[
    // Field-naming shape: stated on create_schema's own field description.
    "no-name-title-field",
    // Field-source discipline: not an argument shape, but paired here with
    // the other four per ADR-064's "argument shape lives on the tool schema"
    // grouping rather than getting a sixth, one-off list.
    "fields-from-request-only",
    // title_template/field pairing: stated on create_schema's title_template
    // description.
    "name-placeholder-exception",
    // Enum value/label casing: stated on create_schema's enum field
    // description.
    "enum-format",
    // Edge field shape (coreValues, closed vocabulary, reserved relationship
    // names): stated on the `edgeFields` property of `relationships` items in
    // both create_schema's and update_schema's tool schema
    // (packages/agent/src/local_agent/tools.rs).
    "enum-edge-fields",
];

/// The built-in skill seeds, one per [`skill_seeds`] entry, in its order.
pub fn seed_skill_nodes() -> Vec<NodeTemplate> {
    skill_seeds().iter().map(SkillSeed::template).collect()
}

/// Link each built-in skill to the schemas its file names, through
/// `applies_to`, and to the seeded nodes it is handed over with, through
/// `attached_to`.
///
/// Runs after the skills are seeded, on every open. The `applies_to` links
/// are reasserted each time: one that was removed is made again, and a link
/// the file marks gets its `offered` mark back. The
/// `attached_to` links follow the rule every other seeded aspect follows
/// (ADR-072): one the user deleted stays deleted, a shipped change to them is
/// put to the user as pending when they edited them, and a reset of the skill
/// restores them ([`NodeService::reconcile_seeded_links`]).
pub async fn link_seeded_skills(node_service: &NodeService) -> Result<(), NodeServiceError> {
    link_applies_to(node_service).await?;
    node_service
        .reconcile_seeded_links(&shipped_attached_to())
        .await
}

/// What every built-in skill ships attached to, a skill with none included so
/// that a shipped change removing its last link reaches an existing database.
pub fn shipped_attached_to() -> Vec<ShippedLinks<'static>> {
    skill_seeds()
        .iter()
        .map(|seed| ShippedLinks {
            skill_id: seed.id,
            targets: seed.attached_to,
        })
        .collect()
}

/// What the built-in skill `skill_id` ships attached to. `None` when no
/// built-in skill has that id.
pub fn shipped_attached_to_for(skill_id: &str) -> Option<ShippedLinks<'static>> {
    shipped_attached_to()
        .into_iter()
        .find(|links| links.skill_id == skill_id)
}

/// Make the `applies_to` links each seed's file names, with the `offered` mark
/// on the ones its `offered_for` names.
async fn link_applies_to(node_service: &NodeService) -> Result<(), NodeServiceError> {
    let linked: Vec<&SkillSeed> = skill_seeds()
        .iter()
        .filter(|seed| !seed.applies_to.is_empty())
        .collect();
    let skill_ids: Vec<String> = linked.iter().map(|seed| seed.id.to_string()).collect();
    let existing = node_service
        .store()
        .get_edge_targets_by_source(&skill_ids, SKILL_APPLIES_TO)
        .await
        .map_err(NodeServiceError::from_store)?;
    let marked = node_service
        .store()
        .get_flagged_edge_targets(SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED)
        .await
        .map_err(NodeServiceError::from_store)?;
    let has = |links: &HashMap<String, Vec<String>>, seed: &SkillSeed, target: &str| {
        links
            .get(seed.id)
            .is_some_and(|targets| targets.iter().any(|t| t == target))
    };

    for seed in linked {
        for target_id in seed.applies_to {
            let offered = seed.offered_for.contains(target_id);
            let edge = if offered {
                serde_json::json!({ SKILL_APPLIES_TO_OFFERED: true })
            } else {
                serde_json::json!({})
            };
            // One link that fails does not cost the other skills theirs.
            let written = if !has(&existing, seed, target_id) {
                node_service
                    .create_relationship(seed.id, SKILL_APPLIES_TO, target_id, edge)
                    .await
                    .map(|_| ())
            } else if offered && !has(&marked, seed, target_id) {
                // The mark is reasserted as the link is. An unmarked shipped
                // link is left as it stands, so a mark the user set stays.
                mark_link(node_service, seed.id, target_id).await
            } else {
                continue;
            };
            if let Err(e) = written {
                tracing::warn!(skill = seed.title, target = target_id, error = %e, "Failed to link a seeded skill");
            }
        }
    }
    Ok(())
}

/// Set the `offered` mark on the existing `applies_to` link from `skill_id`
/// to `target_id`. An update replaces the edge's properties whole, so the
/// mark is written into what the edge already holds and nothing else on it is
/// lost.
async fn mark_link(
    node_service: &NodeService,
    skill_id: &str,
    target_id: &str,
) -> Result<(), NodeServiceError> {
    let stored = node_service
        .store()
        .get_relationship_record(skill_id, target_id, SKILL_APPLIES_TO)
        .await
        .map_err(NodeServiceError::from_store)?
        .map(|record| record.properties);
    let mut properties = match stored {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    properties.insert(
        SKILL_APPLIES_TO_OFFERED.to_string(),
        serde_json::Value::Bool(true),
    );
    node_service
        .update_relationship_properties(
            skill_id,
            SKILL_APPLIES_TO,
            target_id,
            serde_json::Value::Object(properties),
        )
        .await
}

/// The guidance of the built-in skill with node id `skill_id`, for an agent
/// outside the app, when `stored` (the skill's guidance as the graph holds
/// it) is still what the seed installs.
///
/// `None` when no built-in skill has that id, or when the stored guidance
/// differs from the seed's in any line: a user who edited, added to or cut
/// from a built-in skill is served what they wrote. The stored text itself
/// decides, not a flag beside it, so no way of changing the guidance can be
/// missed.
pub fn external_skill_body(skill_id: &str, stored: &str) -> Option<String> {
    // A body is parsed into nodes and rendered back, which keeps every
    // line and may change the blank lines between them.
    fn lines(markdown: &str) -> impl Iterator<Item = &str> {
        markdown
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty())
    }
    let seed = skill_seeds().iter().find(|seed| seed.id == skill_id)?;
    lines(stored)
        .eq(lines(&seed.template().markdown_content))
        .then(|| seed.external_body())
}

/// The built-in tool seeds, one per [`crate::local_agent::tools::Tool`], in
/// registry order.
///
/// Each template produces one `tool-native` node bridging graph storage to a
/// deterministic Rust handler, under the tool's fixed id. Fields:
/// - `handler`: stable key into the handler registry (matches `Tool::name()`)
/// - `description`: embedded for semantic tool discovery
/// - `parameter_schema`: typed JSON Schema the model uses when calling the tool
/// - `enabled`: `true`; a native tool is offered whatever it says
/// - `cli_command`: the `nodespace` command that does the same thing, for a
///   tool that has one
pub fn seed_tool_nodes() -> Vec<NodeTemplate> {
    use crate::local_agent::tools::Tool;
    Tool::ALL
        .iter()
        .map(|tool| {
            let def = tool.definition();
            let mut root_properties = serde_json::json!({
                "handler": def.name,
                "description": def.description,
                "parameter_schema": def.parameters_schema,
                "enabled": true,
            });
            if let Some(command) = tool.cli_command() {
                root_properties["cli_command"] = serde_json::json!(command);
            }
            NodeTemplate {
                id: tool.seed_id().to_string(),
                title: def.name.clone(),
                root_node_type: CoreNodeType::ToolNative.as_str().to_string(),
                root_properties,
                child_node_type: None,
                tier: SeedTier::System,
                markdown_content: String::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod skill_file_tests {
    use super::*;

    /// A skill file with every key set, whose `key: value` lines a test can
    /// remove or replace.
    const COMPLETE: &str = "---\n\
id: 00000000-0000-4000-8000-000000000001\n\
title: A Test Skill\n\
use_for: Do a test thing.\n\
not_for: Do another thing.\n\
tools:\n  - get_node\n\
max_iterations: 3\n\
role: procedure\n\
applies_to:\n  - issue\n  - text\n\
offered_for:\n  - issue\n\
attached_to:\n  - Awaiting review\n\
---\n\
The body.\n";

    fn leak(text: String) -> &'static str {
        text.leak()
    }

    fn read_one(text: &str) -> Result<Vec<SkillSeed>, Vec<String>> {
        read_skill_seeds(&[("test.md", leak(text.to_string()))])
    }

    fn errors_of(text: &str) -> String {
        read_one(text)
            .err()
            .unwrap_or_else(|| panic!("must not read:\n{text}"))
            .join("\n")
    }

    #[test]
    fn every_shipped_skill_file_reads() {
        assert_eq!(
            read_skill_seeds(SKILL_FILES).map(|seeds| seeds.len()),
            Ok(SKILL_FILES.len())
        );
        assert!(!skill_seeds().is_empty());
    }

    #[test]
    fn a_complete_file_reads_with_its_names_resolved() {
        let seeds = read_one(COMPLETE).expect("reads");
        let seed = &seeds[0];
        assert_eq!(seed.file, "test.md");
        assert_eq!(seed.id, "00000000-0000-4000-8000-000000000001");
        assert_eq!(seed.title, "A Test Skill");
        assert_eq!(seed.use_for, "Do a test thing.");
        assert_eq!(seed.not_for, Some("Do another thing."));
        assert_eq!(seed.tools, ["get_node"]);
        assert_eq!(seed.max_iterations, 3);
        assert_eq!(seed.role, SkillRole::Procedure);
        assert_eq!(seed.applies_to, ["issue", "text"]);
        assert_eq!(seed.offered_for, ["issue"]);
        assert_eq!(
            seed.attached_to,
            [nodespace_core::services::query_service::core_queries::AWAITING_REVIEW_QUERY_ID]
        );
        assert_eq!(seed.body, "The body.\n");
    }

    #[test]
    fn the_optional_keys_default_to_none_and_empty() {
        let text = COMPLETE
            .replace("not_for: Do another thing.\n", "")
            .replace("applies_to:\n  - issue\n  - text\n", "")
            .replace("offered_for:\n  - issue\n", "")
            .replace("attached_to:\n  - Awaiting review\n", "");
        let seed = read_one(&text).expect("reads")[0];
        assert_eq!(seed.not_for, None);
        assert!(seed.applies_to.is_empty());
        assert!(seed.offered_for.is_empty());
        assert!(seed.attached_to.is_empty());
    }

    #[test]
    fn a_file_without_a_required_key_does_not_read() {
        for (line, key) in [
            ("id: 00000000-0000-4000-8000-000000000001\n", "id"),
            ("title: A Test Skill\n", "title"),
            ("use_for: Do a test thing.\n", "use_for"),
            ("tools:\n  - get_node\n", "tools"),
            ("max_iterations: 3\n", "max_iterations"),
            ("role: procedure\n", "role"),
        ] {
            let errors = errors_of(&COMPLETE.replace(line, ""));
            assert!(
                errors.contains("test.md") && errors.contains(&format!("missing field `{key}`")),
                "{key}: {errors}"
            );
        }
    }

    #[test]
    fn two_files_with_one_id_or_one_title_do_not_read() {
        let other_title = leak(COMPLETE.replace("title: A Test Skill", "title: Another"));
        let errors =
            read_skill_seeds(&[("a.md", leak(COMPLETE.to_string())), ("b.md", other_title)])
                .unwrap_err()
                .join("\n");
        assert!(
            errors.contains("b.md: id 00000000-0000-4000-8000-000000000001 is also a.md's"),
            "{errors}"
        );

        let other_id = leak(COMPLETE.replace("-000000000001", "-000000000002"));
        let errors = read_skill_seeds(&[("a.md", leak(COMPLETE.to_string())), ("b.md", other_id)])
            .unwrap_err()
            .join("\n");
        assert!(
            errors.contains("b.md: title \"A Test Skill\" is also a.md's"),
            "{errors}"
        );
    }

    #[test]
    fn a_name_that_does_not_resolve_does_not_read() {
        for (from, to, expected) in [
            (
                "  - issue\n  - text\n",
                "  - issue\n  - txet\n",
                "`applies_to` names `txet`, which is not a core type",
            ),
            (
                "  - Awaiting review\n",
                "  - Awaiting reveiw\n",
                "`attached_to` names `Awaiting reveiw`, which is not a saved query that ships",
            ),
            (
                "  - get_node\n",
                "  - get_nod\n",
                "`tools` names `get_nod`, which is not a tool",
            ),
            (
                "offered_for:\n  - issue\n",
                "offered_for:\n  - spec\n",
                "`offered_for` names `spec`, which `applies_to` does not",
            ),
        ] {
            let errors = errors_of(&COMPLETE.replace(from, to));
            assert!(errors.contains(expected), "{expected}: {errors}");
        }
    }

    #[test]
    fn a_malformed_file_does_not_read() {
        for (text, expected) in [
            (
                COMPLETE.replacen("---\n", "", 1),
                "does not open with a `---`",
            ),
            (
                COMPLETE.replace("---\nThe body.", "The body."),
                "no closing `---` line",
            ),
            (
                COMPLETE.replace("role: procedure", "role: procedure\nuse-for: typo"),
                "unknown field `use-for`",
            ),
            (
                COMPLETE.replace("role: procedure", "role: procedure\nrole: tool"),
                "duplicate field `role`",
            ),
            (COMPLETE.replace("role: procedure", "role: lane"), "role"),
        ] {
            let errors = errors_of(&text);
            assert!(errors.contains(expected), "{expected}: {errors}");
        }
    }

    /// The ids code names a skill by are ids of shipped skill files.
    #[test]
    fn every_named_skill_id_is_a_shipped_skill() {
        for id in [
            PLAY_AUTHORING_SKILL_ID,
            IMPLEMENTING_AN_ISSUE_SKILL_ID,
            REVIEWING_AN_ISSUE_SKILL_ID,
            ADDRESSING_REVIEW_FINDINGS_SKILL_ID,
            ASKING_THE_USER_SKILL_ID,
            EXPLAINING_SKILL_ID,
            CREATING_AN_ISSUE_SKILL_ID,
            EDITING_AN_ISSUE_SKILL_ID,
            ANSWERING_A_QUESTION_SKILL_ID,
            QUERY_BUILDING_SKILL_ID,
            SCHEMA_CHANGING_SKILL_ID,
        ] {
            assert!(
                skill_seeds().iter().any(|seed| seed.id == id),
                "{id} names no shipped skill"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use nodespace_core::markdown::prepare_nodes_from_template;

    use super::*;

    fn tmpl_skill(tmpl: &NodeTemplate) -> SkillFields {
        SkillFields::from_properties(&tmpl.root_properties)
            .unwrap_or_else(|e| panic!("seed '{}' must decode as a skill: {e}", tmpl.title))
    }

    fn tmpl_tool_whitelist(tmpl: &NodeTemplate) -> Vec<String> {
        tmpl_skill(tmpl).tool_whitelist
    }

    /// The seeded body of the skill titled `title`, rule includes resolved.
    fn skill_body(title: &str) -> String {
        seed_skill_nodes()
            .into_iter()
            .find(|s| s.title == title)
            .unwrap_or_else(|| panic!("no seeded skill titled {title:?}"))
            .markdown_content
    }

    /// The include markers a seed body carries, by rule id.
    fn included_rule_ids(body: &str) -> Vec<&str> {
        body.split("<!-- include: ")
            .skip(1)
            .filter_map(|rest| rest.split(" -->").next())
            .collect()
    }

    /// A skill body is the file's text: plain Markdown with no frontmatter,
    /// every rule it includes is a real one, and it opens with its guidance
    /// rather than a heading, for either audience.
    ///
    /// A leading `# <Name> Guidance` became the skill's only direct child,
    /// repeating the skill's own name where a user reads it as a second skill.
    /// The name and purpose are already shown with the body wherever it is
    /// read.
    #[test]
    fn skill_bodies_are_plain_markdown_files_whose_includes_resolve() {
        for seed in skill_seeds() {
            assert!(
                !seed.body.starts_with("---"),
                "{} starts with frontmatter",
                seed.title
            );
            // Panics on an include that names no rule.
            for (audience, resolved) in [
                ("local agent", seed.template().markdown_content),
                ("external agent", seed.external_body()),
            ] {
                assert!(
                    !resolved.contains("<!--"),
                    "{} has an unresolved include marker for the {audience}",
                    seed.title
                );
                assert!(
                    !resolved.trim_start().starts_with('#'),
                    "{} opens with a heading for the {audience}",
                    seed.title
                );
            }
        }
    }

    /// No skill shows a child that repeats its name.
    #[test]
    fn no_seed_skill_child_repeats_the_skills_name() {
        for seed in seed_skill_nodes() {
            let nodes = prepare_nodes_from_template(&seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            for child in &nodes[1..] {
                let text = child.content.trim_start_matches('#').trim();
                assert!(
                    !text.starts_with(seed.title.as_str()),
                    "skill {:?} has a child that opens with its own name: {:?}",
                    seed.title,
                    child.content
                );
            }
        }
    }

    /// Every interaction rule and every procedure rule is included by at
    /// least one seed skill or resident guidance section.
    ///
    /// A rule is registered in a table and published by an include marker in
    /// a body, and nothing ties the two: `relationship-reverse-traversal` was
    /// registered and included nowhere, so neither audience was ever shown
    /// it. One marker serves both audiences, so a rule a body includes
    /// reaches the local agent in its tool form and an agent outside the app
    /// in its CLI form. A rule a resident guidance section includes, such as
    /// `node-reference-link`, reaches the local agent in every turn, and an
    /// agent outside the app through its region of the shipped `SKILL.md`;
    /// that region is a `GeneratedRegion` in `packages/cli/examples/
    /// gen_skill_md.rs`, which a guidance-only rule needs as well.
    ///
    /// Schema rules have their own check,
    /// `schema_rules_are_wired_or_explicitly_excluded`, which also allows the
    /// ones [`SCHEMA_RULES_NOT_IN_PROMPT`] names.
    #[test]
    fn every_interaction_and_procedure_rule_reaches_a_seed_skill() {
        let included: std::collections::HashSet<&str> = skill_seeds()
            .iter()
            .map(|seed| seed.body)
            .chain(
                crate::prompt_assembler::GUIDANCE_SEEDS
                    .iter()
                    .map(|seed| seed.body),
            )
            .flat_map(included_rule_ids)
            .collect();

        let registered = crate::skill_rules::INTERACTION_RULES
            .iter()
            .map(|r| r.id)
            .chain(crate::skill_rules::PROCEDURE_RULES.iter().map(|r| r.id));
        let unreached: Vec<&str> = registered.filter(|id| !included.contains(id)).collect();

        assert!(
            unreached.is_empty(),
            "these rules are registered in skill_rules.rs but no seed skill or guidance section \
             includes them, so no agent is ever shown them: {}. Include each in the body of the \
             skill it belongs to (packages/agent/src/seeds/skills/), or delete the rule.",
            unreached.join(", ")
        );
    }

    /// Every built-in skill that has an agent write a pull request or a
    /// commit into the issue's `pull_request` or `commits` field, or read
    /// one from it, is a skill in which the agent then names it in a note, a
    /// finding or a message to the user. Each includes the one rule that says
    /// to write it as a link to its page on the code host, so the reader is
    /// not left to work out which repository a bare number or hash is in.
    #[test]
    fn every_skill_that_handles_pull_requests_or_commits_links_them() {
        let mut handles = Vec::new();
        for seed in skill_seeds() {
            let mut reaches = false;
            for (audience, resolved) in [
                ("local agent", seed.template().markdown_content),
                ("external agent", seed.external_body()),
            ] {
                if !(resolved.contains("pull_request") || resolved.contains("commits")) {
                    continue;
                }
                reaches = true;
                assert!(
                    resolved.contains(crate::skill_rules::CODE_HOST_LINK.imperative),
                    "{} names a pull request or a commit for the {audience} but does not \
                     include `code-host-link`",
                    seed.title
                );
            }
            if reaches {
                handles.push(seed.title);
            }
        }
        handles.sort_unstable();
        assert_eq!(
            handles,
            [
                "Addressing Review Findings",
                "Completing an Issue",
                "Implementing an Issue",
                "Reviewing an Issue",
            ],
            "the skills that handle a pull request or a commit changed; check each one \
             includes `code-host-link`"
        );
    }

    /// Each value an enum field of a built-in schema stores, with every label
    /// the schemas give it.
    fn core_enum_labels() -> std::collections::BTreeMap<String, Vec<String>> {
        let mut labels = std::collections::BTreeMap::<String, Vec<String>>::new();
        for schema in nodespace_core::models::core_schemas::get_core_schemas() {
            for field in schema.fields.iter().chain(&schema.custom_fields) {
                for value in field.core_values.iter().flatten() {
                    labels
                        .entry(value.value.clone())
                        .or_default()
                        .push(value.label.clone());
                }
            }
        }
        labels
    }

    /// Where `text` names the stored value of a built-in enum in backticks
    /// other than beside one of its labels, as `Label (`value`)`: one entry
    /// per such place, naming the value. A field's `protection` level
    /// (`core`, `user`, `system`) is a schema attribute a skill quotes as the
    /// schema writes it, and is spelled like a query's `generated_by` values,
    /// so those words are not checked.
    fn stored_values_named_without_a_label(text: &str) -> Vec<String> {
        use nodespace_core::models::SchemaProtectionLevel;
        let protection: Vec<String> = [
            SchemaProtectionLevel::Core,
            SchemaProtectionLevel::User,
            SchemaProtectionLevel::System,
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let mut bare = Vec::new();
        for (value, labels) in core_enum_labels() {
            if protection.contains(&value) {
                continue;
            }
            let needle = format!("`{value}`");
            for (at, _) in text.match_indices(&needle) {
                let before = &text[..at];
                if !labels
                    .iter()
                    .any(|label| before.ends_with(&format!("{label} (")))
                {
                    bare.push(value.clone());
                }
            }
        }
        bare
    }

    /// A skill's own prose names an enum value by the label a person reads,
    /// and keeps the stored value for the commands and tool calls its rule
    /// includes hold. A list of values gives each label beside its value.
    #[test]
    fn a_skill_names_an_enum_value_by_its_label() {
        for seed in skill_seeds() {
            let bare = stored_values_named_without_a_label(seed.body);
            assert!(
                bare.is_empty(),
                "{} names the stored value of an enum in its prose: {bare:?}. Name each by \
                 its label, or give the label beside it as `Label (`value`)`",
                seed.title
            );
        }
    }

    /// A label written beside a stored value is the one the built-in schema
    /// gives that value, in every skill as each audience reads it, rule
    /// includes resolved.
    #[test]
    fn a_label_beside_a_value_is_the_schemas() {
        let labels = core_enum_labels();
        for seed in skill_seeds() {
            for resolved in [seed.template().markdown_content, seed.external_body()] {
                for (value, known) in &labels {
                    let needle = format!(" (`{value}`)");
                    for (at, _) in resolved.match_indices(&needle) {
                        let before = &resolved[..at];
                        assert!(
                            known.iter().any(|label| before.ends_with(label.as_str())),
                            "{} gives `{value}` a label the schema does not hold: ...{}; \
                             the schema's labels are {known:?}",
                            seed.title,
                            &before[before.len().saturating_sub(30)..]
                        );
                    }
                }
            }
        }
    }

    /// The skills that report an issue's status or priority to a person tell
    /// the agent to name each value by its label.
    #[test]
    fn the_issue_skills_name_an_enum_value_by_its_label() {
        let rule = crate::skill_rules::ENUM_LABEL;
        let mut including: Vec<&str> = skill_seeds()
            .iter()
            .filter(|seed| {
                let local = seed.template().markdown_content.contains(rule.imperative);
                let external = seed.external_body().contains(rule.prose);
                assert_eq!(
                    local, external,
                    "{} includes `enum-label` for one audience only",
                    seed.title
                );
                local
            })
            .map(|seed| seed.title)
            .collect();
        including.sort_unstable();
        assert_eq!(
            including,
            [
                "Addressing Review Findings",
                "Answering a Question",
                "Completing an Issue",
                "Creating an Issue",
                "Editing an Issue",
                "Implementing an Issue",
                "Reviewing an Issue",
            ]
        );
    }

    /// `body` without the value of each `"action_type"` key. A play rule's
    /// action types (`update_node`, `create_node`) are spelled like the local
    /// agent's tools and are not them: they are part of the rule payload both
    /// audiences write.
    fn without_action_types(body: &str) -> String {
        const KEY: &str = "\"action_type\": \"";
        let mut out = String::with_capacity(body.len());
        let mut rest = body;
        while let Some(at) = rest.find(KEY) {
            out.push_str(&rest[..at + KEY.len()]);
            let value = &rest[at + KEY.len()..];
            rest = &value[value.find('"').unwrap_or(value.len())..];
        }
        out.push_str(rest);
        out
    }

    /// What an agent outside the app is served names nothing it cannot use:
    /// none of the local agent's tools, and none of the prompt blocks only
    /// the local agent is shown.
    ///
    /// A body's own prose is shared by both audiences, so a tool named there
    /// reaches the external rendering unchanged. A step that has to name how
    /// it is done belongs in a rule, which has a form for each audience.
    #[test]
    fn a_skill_served_to_an_external_agent_names_no_in_app_tool() {
        let tools: Vec<&str> = crate::local_agent::tools::Tool::ALL
            .iter()
            .map(|t| t.name())
            .collect();
        let prompt_blocks = ["MENTIONED ENTITIES", "EXISTING SCHEMAS"];

        let mut leaks = Vec::new();
        for seed in skill_seeds() {
            let body = without_action_types(&seed.external_body());
            for token in body.split(|c: char| !c.is_alphanumeric() && c != '_') {
                if tools.contains(&token) {
                    leaks.push(format!("{} names the tool `{token}`", seed.title));
                }
            }
            for block in prompt_blocks {
                if body.contains(block) {
                    leaks.push(format!("{} names the prompt block {block:?}", seed.title));
                }
            }
            assert!(
                body.contains("nodespace "),
                "{} tells an external agent nothing it can run: its rendering names no \
                 `nodespace` command",
                seed.title
            );
        }
        leaks.sort();
        leaks.dedup();

        assert!(
            leaks.is_empty(),
            "the external rendering of these skills names something only the local agent \
             has:\n{}\nMove the step into a rule fragment (packages/agent/src/seeds/rules/) \
             whose `skill-md` form names the CLI command instead.",
            leaks.join("\n")
        );
    }

    /// A skill's description is served beside its body, and is not rendered
    /// per audience: it is the stored, embedded text retrieval is tuned on, so
    /// rewording one moves that skill's score on every request. Graph
    /// Editing's names `update_task_status`, and an agent outside the app
    /// reads that name in the fetch's `description` line. Its body gives the
    /// CLI command for the same step.
    ///
    /// Pinned so the exception stays at one: a description added or reworded
    /// to name a tool fails here.
    #[test]
    fn only_graph_editings_description_names_an_in_app_tool() {
        let tools: Vec<&str> = crate::local_agent::tools::Tool::ALL
            .iter()
            .map(|t| t.name())
            .collect();
        let naming_a_tool: Vec<&str> = skill_seeds()
            .iter()
            .filter(|seed| {
                seed.use_for
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|token| tools.contains(&token))
            })
            .map(|seed| seed.title)
            .collect();
        assert_eq!(naming_a_tool, vec!["Graph Editing"]);
    }

    /// A built-in skill is looked up for an external fetch by its node id,
    /// and rendered for it only while its stored guidance is the seed's.
    #[test]
    fn external_skill_body_is_served_for_a_seed_whose_guidance_is_untouched() {
        for seed in skill_seeds() {
            let stored = seed.template().markdown_content;
            assert_eq!(
                external_skill_body(seed.id, &stored),
                Some(seed.external_body()),
                "{}",
                seed.title
            );
            // Parsing into nodes and rendering back may change blank lines.
            let respaced = stored.replace("\n\n", "\n");
            assert_eq!(
                external_skill_body(seed.id, &respaced),
                Some(seed.external_body()),
                "{}",
                seed.title
            );

            // Edited, added to, or cut: the user's text is theirs.
            let added = format!("{stored}\n\nOur team archives instead of deleting.");
            assert_eq!(external_skill_body(seed.id, &added), None, "{}", seed.title);
            let cut: String = stored.lines().skip(1).collect::<Vec<_>>().join("\n");
            assert_eq!(external_skill_body(seed.id, &cut), None, "{}", seed.title);
        }
        assert_eq!(external_skill_body("not-a-seeded-skill", "anything"), None);
    }

    /// Relationship Management carries the direction rule and the
    /// reverse-traversal rule from their shared fragments, so each audience
    /// reads them in its own vocabulary.
    #[test]
    fn relationship_rules_reach_both_audiences_from_one_fragment() {
        let seed = skill_seeds()
            .iter()
            .find(|s| s.title == "Relationship Management")
            .expect("Relationship Management must be seeded");
        let local = seed.template().markdown_content;
        let external = seed.external_body();

        for rule in [
            crate::skill_rules::RELATIONSHIP_DIRECTION,
            crate::skill_rules::RELATIONSHIP_REVERSE_TRAVERSAL,
        ] {
            assert!(local.contains(rule.imperative), "{} (local)", rule.id);
            assert!(external.contains(rule.prose), "{} (external)", rule.id);
        }
        assert!(local.contains("from_id is the record that ACTS"), "{local}");
        assert!(
            external.contains("`--from` is the record that ACTS"),
            "{external}"
        );
    }

    /// Every `SCHEMA_RULES` entry must either reach the in-app agent prompt
    /// (the Schema Creation skill's body) or be named in
    /// [`SCHEMA_RULES_NOT_IN_PROMPT`] with a reason.
    ///
    /// This is a distinct guard from
    /// `packages/cli/tests/it/skill_md_generation.rs`'s
    /// `every_schema_rule_reaches_the_skill`, which only checks that
    /// `rule.prose` reaches the shipped `SKILL.md` — the external shell
    /// agent's surface. Neither that test nor the `prompt_assembly_snapshot`
    /// golden can catch a rule that never reaches that body: an unwired
    /// rule never enters the rendered prompt, so the golden never changes,
    /// and the SKILL.md test only ever looks at the other renderer's output.
    /// `DELETE_A_SCHEMA` shipped exactly that gap once for real before this
    /// test existed — registered, rendered into SKILL.md, and never
    /// included there, so the in-app local agent (holding both
    /// `create_schema` and `delete_node`) never saw it.
    #[test]
    fn schema_rules_are_wired_or_explicitly_excluded() {
        let prompt = skill_body("Schema Creation");

        let mut unaccounted = Vec::new();
        let mut wrongly_excluded = Vec::new();

        for rule in crate::skill_rules::SCHEMA_RULES {
            let wired = prompt.contains(rule.imperative);
            let excluded = SCHEMA_RULES_NOT_IN_PROMPT.contains(&rule.id);

            if wired && excluded {
                // A rule can't be both interpolated into the prompt and
                // recorded as prose-only — the exclusion list would be
                // actively wrong, not merely stale.
                wrongly_excluded.push(rule.id);
            } else if !wired && !excluded {
                unaccounted.push(rule.id);
            }
        }

        assert!(
            wrongly_excluded.is_empty(),
            "these SCHEMA_RULES entries are BOTH included in \
             seeds/skills/schema-creation.md AND listed in SCHEMA_RULES_NOT_IN_PROMPT: {}. \
             Remove them from SCHEMA_RULES_NOT_IN_PROMPT — it must only name rules that \
             are prose-only by design.",
            wrongly_excluded.join(", ")
        );

        assert!(
            unaccounted.is_empty(),
            "these SCHEMA_RULES entries are neither included in \
             seeds/skills/schema-creation.md (the in-app agent prompt) nor listed in \
             SCHEMA_RULES_NOT_IN_PROMPT (packages/agent/src/skill_pipeline.rs): {}. \
             Either include each one in that body, or — \
             if the omission is deliberate, e.g. a field/enum shape rule that belongs on \
             create_schema's own tool schema per ADR-064 — add it to \
             SCHEMA_RULES_NOT_IN_PROMPT with a comment explaining why.",
            unaccounted.join(", ")
        );
    }

    #[test]
    fn seed_skills_have_valid_properties() {
        let seeds = seed_skill_nodes();
        assert_eq!(seeds.len(), 36, "Should have 36 seed skills");

        for seed in &seeds {
            assert!(!seed.title.is_empty());
            // Decoding also rejects a non-positive max_iterations.
            let skill = tmpl_skill(seed);
            assert!(
                !skill.use_for.is_empty(),
                "Skill '{}' must have a non-empty use_for",
                seed.title
            );
            assert!(
                !skill.tool_whitelist.is_empty(),
                "Skill '{}' must have tools",
                seed.title
            );
            assert!(
                !seed.markdown_content.is_empty(),
                "Skill '{}' must have non-empty markdown_content (instructions for the model)",
                seed.title
            );
        }
    }

    /// The Node Creation skill must tell the model what to do with a user value
    /// that no listed schema field covers.
    ///
    /// Without this, the guidance only ever covered values that MATCH a listed
    /// field, and a supplied particular with no home was silently discarded
    /// while the user was told the record saved — the agent-matrix scenario-4
    /// failure ("replacement cost 2400" against a schema with no cost field,
    /// where the model replied that the schema "does not currently support
    /// logging replacement costs" and persisted zero properties). Storage
    /// accepts undeclared keys (proved by
    /// `core/tests/it/create_node_property_persistence_test.rs`), so this gap was
    /// purely in what the model was told.
    #[test]
    fn node_creation_guidance_covers_values_with_no_matching_field() {
        let seeds = seed_skill_nodes();
        let node_creation = seeds
            .iter()
            .find(|s| s.title == "Node Creation")
            .expect("Node Creation skill must exist");
        let md = &node_creation.markdown_content;

        assert!(
            md.contains("VALUES WITH NO MATCHING FIELD"),
            "Node Creation guidance must address values the listed fields don't cover"
        );
        // The two failure modes actually observed, both named explicitly so a
        // future reword that drops either one fails here rather than in an eval.
        assert!(
            md.contains("NEVER drop the value silently"),
            "guidance must forbid discarding an unmatched value"
        );
        // Pins the RULE, not the quoted symptom: a reword that keeps the
        // prohibition but drops the exact phrase should still pass.
        assert!(
            md.contains("NEVER drop the value silently") && md.contains("refuses the call"),
            "guidance must forbid discarding a value and say what happens to the call"
        );
        // Adding the field is the user's decision (ADR-112 section 11), not a
        // schema round-trip the model takes on its own.
        assert!(
            md.contains("NEVER call create_schema or update_schema to add the field yourself"),
            "guidance must keep the model from adding the field itself"
        );
        let whitelist = tmpl_tool_whitelist(node_creation);
        assert!(
            !whitelist.contains(&"create_schema".to_string())
                && !whitelist.contains(&"update_schema".to_string()),
            "whitelist must not offer a schema escape hatch the guidance forbids"
        );
    }

    /// The Relationship Management and Organization guidance
    /// taught `relation_type` at three call sites while `create_relationship`
    /// and `get_related_nodes` both require `relationship_type` -- a model
    /// that trusted the guidance it was just shown got rejected outright by
    /// `#[serde(deny_unknown_fields)]`. Pins BOTH sides of the same rule
    /// `both_surfaces_agree_on_the_undeclared_key_rule` above pins for Node
    /// Creation: the guidance text names the same parameter the tool schema
    /// actually requires, so a future reword of either side that
    /// reintroduces the mismatch fails here instead of in an eval.
    #[test]
    fn relationship_guidance_teaches_the_real_parameter_name() {
        let seeds = seed_skill_nodes();
        let relationship_md = &seeds
            .iter()
            .find(|s| s.title == "Relationship Management")
            .expect("Relationship Management skill must exist")
            .markdown_content;
        let organization_md = &seeds
            .iter()
            .find(|s| s.title == "Organization")
            .expect("Organization skill must exist")
            .markdown_content;

        let create_relationship_schema = crate::local_agent::tools::Tool::CreateRelationship
            .definition()
            .parameters_schema;
        let required = create_relationship_schema["required"]
            .as_array()
            .expect("create_relationship must declare required parameters");
        let real_param_name = required
            .iter()
            .filter_map(|v| v.as_str())
            .find(|s| s.contains("relationship"))
            .expect("create_relationship's required list must name the relationship-type param");

        for (skill_name, md) in [
            ("Relationship Management", relationship_md),
            ("Organization", organization_md),
        ] {
            assert!(
                md.contains(real_param_name),
                "{skill_name} guidance must teach the tool's actual parameter name \
                 ({real_param_name:?}), got: {md}"
            );
            assert!(
                !md.contains("relation_type"),
                "{skill_name} guidance must not teach `relation_type` -- \
                 create_relationship/get_related_nodes require `relationship_type` \
                 and reject unknown fields, got: {md}"
            );
        }
    }

    /// The same rule must hold on the tool schema itself, which is what the
    /// model sees when routing lands on a skill other than Node Creation.
    #[test]
    fn create_node_tool_description_says_an_undeclared_key_is_refused() {
        let def = crate::local_agent::tools::Tool::CreateNode.definition();
        let props = def.parameters_schema["properties"]["field_values"]["description"]
            .as_str()
            .expect("field_values field must document itself");
        assert!(
            props.contains("is refused"),
            "create_node must say an undeclared key is refused, got: {props}"
        );
        for stale in ["stored as given", "Not limited to the listed fields"] {
            assert!(
                !props.contains(stale),
                "create_node must not say extra keys are kept ({stale:?}), got: {props}"
            );
        }
    }

    /// Both surfaces state the SAME rule, so neither can be reworded into
    /// contradicting the other while its own test stays green.
    ///
    /// The rule is duplicated deliberately: routing does not always land on
    /// Node Creation, and on those turns the tool schema is the only surface
    /// carrying it. Deliberate duplication silently becomes divergence without
    /// something pinning the two together.
    ///
    /// The rule is ADR-112 section 11: a key the type does not declare is
    /// refused, on every type; the agent tells the user which value was
    /// refused, offers the field as a separate request, and does not add the
    /// field itself.
    #[test]
    fn both_surfaces_agree_on_the_undeclared_key_rule() {
        let node_creation_md = seed_skill_nodes()
            .into_iter()
            .find(|s| s.title == "Node Creation")
            .expect("Node Creation skill must exist")
            .markdown_content;
        let tool_desc = crate::local_agent::tools::Tool::CreateNode
            .definition()
            .parameters_schema["properties"]["field_values"]["description"]
            .as_str()
            .expect("field_values field must document itself")
            .to_string();

        for (surface, text) in [
            ("skill find", &node_creation_md),
            ("create_node tool schema", &tool_desc),
        ] {
            let text = text.to_lowercase();
            for part in [
                "refused",
                "which value was refused",
                "offer to add the field to the type as a separate request",
                "add the field yourself",
            ] {
                assert!(
                    text.contains(part),
                    "{surface} must state the undeclared-key rule, missing {part:?}, got: {text}"
                );
            }
            // Polarity: every mention of adding the field yourself is the
            // prohibition, so a surface flipped to "do add the field yourself"
            // fails here although the words are still present.
            let phrase = "add the field yourself";
            let mut seen = 0;
            for (at, _) in text.match_indices(phrase) {
                seen += 1;
                let before = &text[..at];
                assert!(
                    before.ends_with("do not ")
                        || before.ends_with("never call create_schema or update_schema to "),
                    "{surface} must forbid adding the field itself, got: {text}"
                );
            }
            assert!(
                seen > 0,
                "{surface} must say the model does not add the field itself"
            );
            for stale in ["custom", "org", "plugin"].map(|p| format!("{p}:")) {
                assert!(
                    !text.contains(&stale),
                    "{surface} must not teach a prefix ({stale:?}), got: {text}"
                );
            }
        }
    }

    #[test]
    fn seed_skill_template_produces_skill_node() {
        let seeds = seed_skill_nodes();
        for seed in &seeds {
            let nodes = prepare_nodes_from_template(seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            assert!(
                !nodes.is_empty(),
                "Template '{}' produced no nodes",
                seed.title
            );
            let root = &nodes[0];
            assert_eq!(root.node_type, "skill");
            assert_eq!(root.id.len(), 36, "Node ID should be a UUID");
            assert_eq!(root.id.chars().filter(|c| *c == '-').count(), 4);
            assert_eq!(root.content, seed.title);
        }
    }

    /// Skill guidance children must come out as real markdown types (`text`,
    /// `header`, ...), not the retired `prompt` type — the entire point of
    /// `child_node_type: None` on every seed.
    #[test]
    fn seed_skill_children_are_real_markdown_types_not_prompt() {
        let seeds = seed_skill_nodes();
        for seed in &seeds {
            let nodes = prepare_nodes_from_template(seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            assert!(
                nodes.len() > 1,
                "Skill '{}' must have guidance children, not just the root",
                seed.title
            );

            let children = &nodes[1..];
            for child in children {
                assert_ne!(
                    child.node_type, "prompt",
                    "Skill '{}' child must not be typed 'prompt' — that type is retired; \
                     children must be ordinary markdown types",
                    seed.title
                );
                assert!(
                    matches!(child.node_type.as_str(), "header" | "text" | "code-block"),
                    "Skill '{}' child has unexpected node_type '{}' — expected 'header', \
                     'text', or 'code-block'",
                    seed.title,
                    child.node_type
                );
            }
        }
    }

    /// Skills whose guidance carries a worked JSON example must produce real
    /// `code-block` children, not JSON flattened into a prose `text` node.
    ///
    /// The seeding pipeline is a genuine markdown import — `prepare_nodes_from_markdown`
    /// turns ` ``` ` fences into `code-block` nodes — so an unfenced JSON example
    /// silently degrades to paragraph text. Fencing is what makes these examples
    /// round-trip as structured markdown (`render_subtree_markdown` re-emits each
    /// node's content verbatim, fence markers included).
    ///
    /// Neither seed carries a multi-line JSON example any more: both moved
    /// their worked example onto their tool's own description
    /// (`create_node`/`create_schema` in `local_agent/tools.rs`), per
    /// ADR-064 rule 1 and Finding 2 — the model reads the tool schema right
    /// before calling, so that is where the pattern it reproduces should
    /// live, not duplicated into the skill's prose too. This test now pins
    /// the negative: a future edit that re-adds a fenced JSON block to
    /// either skill's markdown_content should be a deliberate, reviewed
    /// choice, not a silent reintroduction of the duplication ADR-064
    /// removed.
    #[test]
    fn seed_skill_json_examples_produce_code_block_children() {
        // Neither seed carries a multi-line JSON worked example any more —
        // see the moved-to-tool-description note above. The rest use inline
        // code spans for short call shapes, which stay in `text`.
        let expected: &[(&str, usize)] = &[("Node Creation", 0), ("Schema Creation", 0)];

        for (title, want_blocks) in expected {
            let seed = seed_skill_nodes()
                .into_iter()
                .find(|s| s.title == *title)
                .unwrap_or_else(|| panic!("No seeded skill titled '{title}'"));
            let nodes = prepare_nodes_from_template(&seed)
                .unwrap_or_else(|e| panic!("Template '{title}' failed: {e:?}"));

            let code_blocks: Vec<&str> = nodes[1..]
                .iter()
                .filter(|n| n.node_type == "code-block")
                .map(|n| n.content.as_str())
                .collect();

            assert_eq!(
                code_blocks.len(),
                *want_blocks,
                "Skill '{title}' should produce {want_blocks} 'code-block' child(ren) from its \
                 fenced JSON example(s), got {}. Unfenced JSON is parsed as prose instead.",
                code_blocks.len()
            );

            for block in &code_blocks {
                assert!(
                    block.starts_with("```json"),
                    "Skill '{title}' code-block should keep its ```json fence verbatim so it \
                     round-trips as markdown, got: {}",
                    block.chars().take(40).collect::<String>()
                );
                let body = block
                    .trim_start_matches("```json")
                    .trim_end_matches("```")
                    .trim();
                serde_json::from_str::<serde_json::Value>(body).unwrap_or_else(|e| {
                    panic!("Skill '{title}' fenced example is not valid JSON: {e}\n{body}")
                });
            }
        }
    }

    // -- Skill whitelist / registry validation ---------------------------

    /// Every tool named in a seed skill's `tool_whitelist` must resolve to a
    /// real entry in the tool registry. This is the registry-backed replacement
    /// for the former per-skill drift detectors: a typo or a reference to a
    /// removed tool fails here instead of silently producing a whitelist entry
    /// that can never match a dispatchable tool.
    #[test]
    fn all_skill_whitelist_tools_are_registered() {
        use crate::local_agent::tools::Tool;
        for seed in seed_skill_nodes() {
            for tool_name in tmpl_tool_whitelist(&seed) {
                assert!(
                    Tool::from_name(&tool_name).is_some(),
                    "Skill '{}' whitelists unknown tool '{}' — it is not in the tool registry \
                     (Tool enum). Fix the name or add the tool to the registry.",
                    seed.title,
                    tool_name
                );
            }
        }
    }

    /// Blast radius is derived from each seeded skill's `tool_whitelist`
    /// (ADR-038), so the derivation must agree with what the seeds actually
    /// declare. This pins the classification against the real seed data rather
    /// than a stub, and fails if a seed's whitelist gains or loses a write tool
    /// without that being an intentional change to its Stage-2 bar.
    ///
    /// Both rungs are pinned, not just the mutating one. `Node Deletion` is
    /// currently the only *destructive* seed, and that is a property of the
    /// seed data rather than of the registry: `removes_user_data` pins that
    /// `delete_node` is the only destructive tool, but nothing there stops a
    /// second seed from whitelisting it. Without the third column, adding
    /// `delete_node` to (say) `Organization` would silently move that skill to
    /// the strictest bar in the system — and change which candidate may
    /// contribute destructive tools at all — while every assertion here still
    /// passed, because `should_mutate` was already `true` for it.
    #[test]
    fn seeded_skills_classify_by_blast_radius_as_expected() {
        let expected_blast_radius = [
            // (title, mutating, destructive)
            ("Node Creation", true, false),
            ("Schema Creation", true, false),
            ("Graph Editing", true, false),
            ("Relationship Management", true, false),
            ("Node Deletion", true, true),
            ("Conflict Journal", true, false),
            ("Node Merge", true, true),
            ("Bulk Import", true, false),
            ("Organization", true, false),
            ("Play Authoring", true, false),
            ("Research & Search", false, false),
        ];

        for (title, should_mutate, should_destroy) in expected_blast_radius {
            let seed = seed_skill_nodes()
                .into_iter()
                .find(|t| t.title == title)
                .unwrap_or_else(|| panic!("seed skill '{title}' must exist"));
            let tools = tmpl_tool_whitelist(&seed);
            // Exercise the production classifier rather than restating its
            // rule: a reimplementation here would keep passing while
            // `skill_is_mutating` regressed, which is the opposite of what
            // this test is for.
            let candidate = crate::agent_types::SkillCandidate {
                id: format!("seed-{title}"),
                name: title.to_string(),
                use_for: String::new(),
                score: 1.0,
                tools: tools.clone(),
                instructions: String::new(),
                schema_metadata: serde_json::json!([]),
                schemas_linked: false,
                role: Default::default(),
                pinned: false,
            };
            let mutates = crate::local_agent::routing::skill_is_mutating(&candidate);
            assert_eq!(
                mutates, should_mutate,
                "skill '{title}' blast radius changed; whitelist is {tools:?}"
            );
            let destroys = crate::local_agent::routing::skill_is_destructive(&candidate);
            assert_eq!(
                destroys, should_destroy,
                "skill '{title}' gained or lost the ability to irreversibly remove user data; \
                 whitelist is {tools:?}. This changes its Stage-2 score bar AND whether it may \
                 contribute destructive tools when it is not the retrieved winner."
            );
        }
    }

    /// A skill's description is EMBEDDED for retrieval, and embeddings have no
    /// notion of negation: a clause saying "not to record, update, or mark"
    /// lands NEARER those intents, not further from them. A description may
    /// therefore contain only words for what the skill DOES.
    ///
    /// Regression test for a measured defect, not a style rule. `Node Deletion`
    /// carried exactly that disclaimer and was retrieved into the Stage-2 top-3
    /// on all 18 turns of a 6-rep run — including every turn that then failed
    /// for want of `update_node`. The user prompt was "mark it that way"; the
    /// word "mark" was in the disclaimer.
    ///
    /// Scoping rules belong in the instruction subtree (read as text), never in
    /// the description (embedded).
    #[test]
    fn no_seeded_use_for_names_operations_it_excludes() {
        // A negation followed, within the same clause, by a verb belonging to a
        // different operation. Matching the PAIR rather than the negation alone
        // keeps this on the failure mode that was actually measured.
        let negations = [
            "not to ",
            "not for ",
            "never ",
            "rather than ",
            "instead of ",
            "do not ",
            "don't ",
        ];
        let rival_verbs = [
            "record", "update", "mark", "look up", "create", "delete", "remove", "search", "edit",
            "modify",
        ];

        for tmpl in seed_skill_nodes() {
            let desc = tmpl_skill(&tmpl).use_for.to_lowercase();

            for neg in negations {
                let Some(at) = desc.find(neg) else { continue };
                let tail = &desc[at..];
                let clause = tail.split(['.', ';']).next().unwrap_or(tail);
                for verb in rival_verbs {
                    assert!(
                        !clause.contains(verb),
                        "skill {:?}'s description contains a negated capability clause \
                         ({neg:?} … {verb:?}): {clause:?}\n\
                         An embedding cannot represent \"not\" — naming an operation here pulls \
                         this skill TOWARD requests for it. Put the scoping rule in the skill's \
                         guidance subtree instead.",
                        tmpl.title,
                    );
                }
            }
        }
    }

    /// The verbs a real deletion request uses must all be present, since
    /// `use_for` is the entire retrieval signal for this skill. Guards the
    /// opposite failure from
    /// `no_seeded_use_for_names_operations_it_excludes`: a `use_for`
    /// narrowed so far that a genuine "get rid of this" no longer matches it.
    #[test]
    fn node_deletion_use_for_carries_the_destructive_verbs() {
        let desc = seed_skill_nodes()
            .into_iter()
            .find(|t| t.title == "Node Deletion")
            .map(|t| tmpl_skill(&t).use_for)
            .expect("Node Deletion must be seeded")
            .to_lowercase();

        for verb in [
            "delete",
            "remove",
            "erase",
            "purge",
            "discard",
            "trash",
            "get rid of",
        ] {
            assert!(
                desc.contains(verb),
                "Node Deletion's description is missing {verb:?}, a verb a real deletion \
                 request may use. Description: {desc:?}"
            );
        }
    }

    /// The words a real linking request uses must all be present, since the
    /// description is the entire retrieval signal for this skill. Regression
    /// test for a measured defect: the prior wording never used the words a
    /// user actually says for linking two things ("point at", "depends on",
    /// "must respect"), so it lost Stage-2 retrieval outright against a real
    /// linking prompt despite `create_relationship` being exactly the tool
    /// that turn needed.
    ///
    /// The linking verbs are asserted too. A draft that carried them bare
    /// crowded Organization out of its own top-3; aimed at "one record to
    /// another" they do not (see
    /// `control_prompt_still_routes_organization_every_rep`), and without
    /// them the skill led none of the linking requests in the confusion
    /// matrix.
    #[test]
    fn relationship_management_use_for_carries_the_linking_verbs() {
        let desc = seed_skill_nodes()
            .into_iter()
            .find(|t| t.title == "Relationship Management")
            .map(|t| tmpl_skill(&t).use_for)
            .expect("Relationship Management must be seeded")
            .to_lowercase();

        for phrase in [
            "points at",
            "depends on",
            "must respect",
            "edge",
            "link",
            "connect",
            "attach",
        ] {
            assert!(
                desc.contains(phrase),
                "Relationship Management's description is missing {phrase:?}, wording a real \
                 linking request may use. Description: {desc:?}"
            );
        }
    }

    /// No write tool may be reachable from only one skill.
    ///
    /// With `RETRIEVAL_TOP_K = 3`, a single-sourced write tool makes its own
    /// availability a lottery: if its sole owner misses the window, the tool
    /// does not exist for that turn and no amount of model reasoning recovers
    /// it. Measured on the locked model, 6 reps of one seeded chain on a warm
    /// index: the write turn failed 3 times, each failure a turn where Graph
    /// Editing placed outside the top 3 and nothing else carried `update_node`.
    ///
    /// Read tools already satisfy this naturally (`get_node` is in seven
    /// skills, `search_nodes` and `search_semantic` in six). This pins the same
    /// property for writes so a future skill split cannot silently reintroduce
    /// the single point of failure.
    ///
    /// `delete_node` is the deliberate exception: `stage2_permitted_names`
    /// admits destructive tools ONLY from the retrieval winner, so a second
    /// owner would widen the surface without widening availability, and
    /// ADR-038 gates the irreversible error hardest.
    #[test]
    fn no_write_tool_is_reachable_from_only_one_skill() {
        use std::collections::HashMap;

        let mut owners: HashMap<String, Vec<String>> = HashMap::new();
        for tmpl in seed_skill_nodes() {
            for tool in tmpl_tool_whitelist(&tmpl) {
                owners.entry(tool).or_default().push(tmpl.title.clone());
            }
        }

        // Tools whose single owner is a deliberate, reasoned exception.
        //
        // `delete_node`: `stage2_permitted_names` admits destructive tools ONLY
        // from the retrieval winner, so a second owner would widen the surface
        // without widening availability. ADR-038 gates the irreversible error
        // hardest, and that outranks convenience here.
        //
        // `create_schema` / `update_schema`: defining or altering a TYPE is a
        // genuinely distinct intent from writing an instance of one, and the
        // guidance for it is long and specific (enum shapes, title templates,
        // relationship-vs-field). Duplicating that whitelist onto an
        // instance-writing skill would offer the type-editing tools on ordinary
        // record writes — the same over-broad-surface failure as a deletion
        // skill being retrieved for a creation request, in the other direction.
        // Schema Creation also retrieves reliably on "I want to track X"
        // phrasing, which is what actually precedes these calls.
        //
        // `create_nodes_from_markdown`: Bulk Import's whitelist is exactly this
        // one tool, and the intent ("import this document") is lexically
        // unmistakable rather than an inflection of another request.
        //
        // `merge_conflict`: the same reasoning as `delete_node` — it archives
        // a node and re-points its edges, an irreversible-feeling structural
        // change. `stage2_permitted_names`-style destructive gating wants this
        // reachable from exactly one retrieval winner (Node Merge), not
        // offered alongside Conflict Journal's lower-stakes
        // dismiss/adopt-existing actions.
        //
        // `update_play`: the same reasoning as `create_schema`. Changing an
        // automation's rules is its own intent with its own long guidance
        // (read first, ask, write the list whole, repair), and no other skill
        // is a plausible home for it. The chat a play's Edit opens pins Play
        // Authoring, so there the tool does not depend on retrieval at all.
        //
        // `reply_to_comment`, `edit_comment`: a comment reply or edit is its
        // own intent, named by its own word ("comment", "reply"), and its
        // rule (never write a comment into the node's content) belongs with
        // its own guidance. Offered from Graph Editing as well, these would
        // sit beside `update_node` with no rule there for choosing.
        //
        // `delete_comment`: the same reasoning as `delete_node`, whose skill
        // it shares.
        const SINGLE_OWNER_BY_DESIGN: &[&str] = &[
            "delete_node",
            "create_schema",
            "update_schema",
            "create_nodes_from_markdown",
            "merge_conflict",
            "update_play",
            "reply_to_comment",
            "edit_comment",
            "delete_comment",
        ];

        // Enumerated from the REGISTRY, not from `owners`. Iterating the map
        // only sees tools some whitelist already mentions, so a write tool
        // removed from every whitelist has zero entries, never appears, and the
        // check meant to catch exactly that passes green — the unreachable case
        // being strictly worse than the single-owner case this test is named
        // for.
        let mut offenders: Vec<String> = crate::local_agent::tools::Tool::ALL
            .iter()
            .filter(|tool| tool.is_write())
            .map(|tool| tool.name())
            .filter(|name| !SINGLE_OWNER_BY_DESIGN.contains(name))
            .filter_map(|name| {
                let skills = owners.get(name).map(Vec::as_slice).unwrap_or_default();
                (skills.len() < 2).then(|| {
                    if skills.is_empty() {
                        format!("{name} (reachable from NO skill)")
                    } else {
                        format!("{name} (only {skills:?})")
                    }
                })
            })
            .collect();
        offenders.sort();

        assert!(
            offenders.is_empty(),
            "these write tools are reachable from fewer than two skills: {}\n\
             With RETRIEVAL_TOP_K = 3 that makes availability a lottery — if the sole owner \
             misses the window the tool does not exist for that turn, whatever the model does. \
             A tool reachable from NO skill is unavailable on every turn. \
             Give each a second plausible owner, or add it to SINGLE_OWNER_BY_DESIGN with the \
             reason.",
            offenders.join(", ")
        );
    }

    /// Pairing a write tool onto a second skill only removes the single point
    /// of failure if the skill's GUIDANCE also says when to reach for it.
    /// Whitelisting alone hands the model two write verbs with no rule for
    /// choosing, and the wrong choice is not a no-op: `create_node` where
    /// `update_node` was meant silently duplicates the user's data, and
    /// `update_node` where `create_node` was meant needs an id that does not
    /// exist.
    ///
    /// Pinned as a property rather than fixed once, because the fix was applied
    /// asymmetrically the first time — Node Creation got a disambiguation
    /// clause, Graph Editing got the tool and no clause at all.
    #[test]
    fn a_skill_carrying_both_write_verbs_disambiguates_them_in_its_guidance() {
        for tmpl in seed_skill_nodes() {
            let tools = tmpl_tool_whitelist(&tmpl);
            let carries = |name: &str| tools.iter().any(|t| t == name);
            if !(carries("create_node") && carries("update_node")) {
                continue;
            }
            for tool in ["create_node", "update_node"] {
                assert!(
                    tmpl.markdown_content.contains(tool),
                    "skill {:?} whitelists both create_node and update_node but its guidance \
                     never names {tool}. A model handed two write verbs with no rule for \
                     choosing picks one by phrasing, and the wrong pick either duplicates the \
                     user's record or writes to an id that does not exist.",
                    tmpl.title,
                );
            }
        }
    }

    /// `update_task_status` is the dedicated verb for a task's status, and a
    /// skill offering it alongside `update_node` has to say so — otherwise the
    /// model reaches for `field_values` and the status silently does not move.
    #[test]
    fn a_skill_carrying_update_task_status_names_it_in_its_guidance() {
        for tmpl in seed_skill_nodes() {
            if !tmpl_tool_whitelist(&tmpl)
                .iter()
                .any(|t| t == "update_task_status")
            {
                continue;
            }
            assert!(
                tmpl.markdown_content.contains("update_task_status"),
                "skill {:?} whitelists update_task_status but never names it in its guidance; \
                 the model will set status through update_node's field_values instead, which \
                 does not move a task's status.",
                tmpl.title,
            );
        }
    }

    #[test]
    fn update_schema_is_reachable_via_search_skills() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        assert!(
            tmpl_tool_whitelist(schema_skill).contains(&"update_schema".to_string()),
            "update_schema must be in Schema Creation tool_whitelist so the model can reach it"
        );
    }

    /// Schema Creation stays non-destructive: deleting a type is a separate
    /// request for Node Deletion, so the skill's body must not tell the model
    /// to delete one itself, and its whitelist must not hold `delete_node`
    /// (which would move it onto the destructive retrieval bar).
    #[test]
    fn schema_creation_sends_schema_deletion_to_node_deletion() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        assert!(
            !tmpl_tool_whitelist(schema_skill).contains(&"delete_node".to_string()),
            "Schema Creation must stay non-destructive"
        );
        let body = skill_body("Schema Creation");
        let rule = body
            .split("DELETING A SCHEMA")
            .nth(1)
            .expect("the delete-a-schema rule is part of the body")
            .split("\n\n")
            .next()
            .unwrap();
        assert!(rule.contains("Node Deletion"), "{rule}");
        assert!(rule.contains("separate"), "{rule}");
        assert!(rule.contains("never call delete_node here"), "{rule}");
        assert!(
            !rule.contains("then delete the schema node"),
            "the rule must not tell the model to delete the schema itself: {rule}"
        );
    }

    /// `UNIQUE_FIELD_FLAGS` reaches the Schema Creation body through an
    /// include marker — a future edit to that file could silently drop the
    /// `unique-field-flags` include with no compiler
    /// error, since the value is still a valid `String` either way. The
    /// `SCHEMA_RULES` structural tests (`no_rule_text_is_empty` etc.) only
    /// check the constant in isolation, not that it actually reaches the
    /// seeded markdown a model sees — this pins the advisory-only claim
    /// specifically, since a model that thinks `unique` is an enforced
    /// constraint could tell a user it will block duplicates, which is false
    /// (see `NodeService::find_duplicate_for`).
    ///
    /// The worked example demonstrating a unique-flagged field lives on
    /// `create_schema`'s own tool description now, per ADR-064 rule 1 and
    /// Finding 2 (the example the model reads right before calling is the
    /// one it reproduces) — checked below by
    /// `create_schema_tool_description_keeps_dev_domain_worked_example`, not
    /// here.
    #[test]
    fn schema_creation_guidance_covers_unique_field_flags() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("uniqueCaseInsensitive"),
            "Schema Creation guidance must mention uniqueCaseInsensitive"
        );
        assert!(
            md.to_lowercase().contains("advisory only"),
            "Schema Creation guidance must state the unique flag is advisory only, \
             not an enforced constraint"
        );
    }

    /// `ADD_ENUM_VALUES` is interpolated through a format-string placeholder
    /// that a future edit can drop with no compiler error, exactly like the
    /// rules pinned above.
    ///
    /// The discrimination is what's load-bearing, not the mention: `add_fields`
    /// is the operation an agent already knows, and reaching for it here
    /// declares a redundant second field instead of extending the vocabulary
    /// the user asked about. So this pins that the guidance names
    /// `add_field_values`, names `add_fields` as the wrong choice, and states
    /// the `extensible`/`enum` gate — a model told only "there is an
    /// add_field_values" would still guess wrong about which fields accept it.
    #[test]
    fn schema_creation_guidance_covers_add_field_values() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("add_field_values"),
            "Schema Creation guidance must name the add_field_values operation"
        );
        assert!(
            md.contains("NOT add_fields"),
            "Schema Creation guidance must steer away from add_fields — it is the \
             operation an agent reaches for by default, and it silently declares a \
             new field instead of extending the existing one"
        );
        assert!(
            md.contains("extensible: true"),
            "Schema Creation guidance must state the extensible gate so the model \
             checks eligibility rather than discovering it through a rejection"
        );
    }

    /// `TITLE_TEMPLATE_PLACEHOLDERS` is interpolated through a format-string
    /// placeholder, exactly like the rules pinned above — a future edit can
    /// drop the `{title_template_placeholders}` slot with no compiler error.
    ///
    /// The premise is what's load-bearing here, not the mention: a real
    /// session misread the original wording ("identity comes from its fields
    /// rather than free-form content") as a structured-data-vs-prose
    /// contrast, so it set a `title_template` on a single-field identity
    /// (producing a redundant duplicate field) and hand-assembled a title for
    /// a genuinely composed identity instead of templating it. This pins
    /// that the guidance states `content` IS the name for entity types
    /// (the missing premise), that `title_template` is for assembling from
    /// two or more fields (not any field-derived identity), and that a
    /// single-field identity goes directly into `content` with no template
    /// and no duplicate field — the three-way discrimination a model needs
    /// to avoid both failure directions.
    #[test]
    fn schema_creation_guidance_covers_title_template_discrimination() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("content is a node's name for entity types"),
            "Schema Creation guidance must state the premise that content is the \
             node's name for entity types — without it, the field-vs-content \
             distinction reads as structured-data-vs-prose instead of \
             one-field-vs-several"
        );
        assert!(
            md.contains("ASSEMBLE a title from two or more fields"),
            "Schema Creation guidance must state that title_template exists to \
             assemble a title from 2+ fields, not merely that identity \
             'comes from fields'"
        );
        assert!(
            md.contains("do NOT set title_template") && md.contains("do NOT add a separate field"),
            "Schema Creation guidance must state that a single-field identity \
             goes directly into content, with no template and no duplicate field"
        );
        assert!(
            md.contains("markdown primitives"),
            "Schema Creation guidance must name markdown primitives as the case \
             where content IS prose, not a name — the exception that keeps the \
             premise from over-generalizing to every node type"
        );
    }

    /// `GROUPING_IS_COLLECTIONS` and `COLLECTION_AT_CREATE_TIME` are
    /// interpolated through format-string placeholders, which a future edit
    /// can drop without any compiler error — the value is a valid `String`
    /// either way, so an unwired rule becomes text the local agent never
    /// sees. Registration in `SCHEMA_RULES`/`INTERACTION_RULES` does not
    /// imply the rule reached the seeded markdown; these pin that it did.
    ///
    /// Both claims are load-bearing rather than decorative. An agent that
    /// still prices a collection as a lookup-create-link sequence picks a
    /// `tags` array over the built-in grouping mechanism, which is the exact
    /// failure the guidance exists to prevent.
    #[test]
    fn schema_creation_guidance_steers_grouping_to_collections() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let md = &schema_skill.markdown_content;

        assert!(
            md.contains("tags"),
            "Schema Creation guidance must name the tags-field false friend"
        );
        assert!(
            md.contains("--collection"),
            "Schema Creation guidance must show the one-call collection form,              not merely assert that collections are preferable"
        );
        assert!(
            md.contains("not more expensive to write than an array element"),
            "Schema Creation guidance must state the cost comparison — an agent              that thinks a collection costs more still reaches for an array"
        );
    }

    /// The Organization skill must teach collection assignment at create time
    /// rather than the lookup-then-link sequence, and must not tell the model
    /// to have the user pre-create a collection the path resolver creates.
    #[test]
    fn organization_guidance_leads_with_the_one_call_form() {
        let seeds = seed_skill_nodes();
        let org_skill = seeds
            .iter()
            .find(|s| s.title == "Organization")
            .expect("Organization skill must exist");
        let md = &org_skill.markdown_content;

        assert!(
            md.contains("create_node takes a collection path directly"),
            "Organization guidance must lead with collection-at-create-time"
        );
        assert!(
            !md.contains("ask the user to create it first"),
            "Organization guidance must not ask the user to pre-create a              collection that resolve_path creates automatically"
        );
    }

    /// A rule that tells the model to "call `foo_bar`" is only actionable if
    /// `foo_bar` is a tool the model actually has. This shipped wrong once:
    /// the `add_field_values` guidance told the model to check eligibility
    /// with `get_schema_definition`, which is the core/CLI-layer RPC name and
    /// not on the local agent's tool surface at all. Nothing caught it —
    /// every other guard checks that a rule *reaches* a prompt, not that what
    /// the rule says is true of the tools that prompt is paired with.
    ///
    /// Scoped to the explicit `call <name>` / `calling <name>` phrasing rather
    /// than every snake_case token, because the rules are dense with
    /// non-tool identifiers (`core_values`, `blocked_by`, `title_template`)
    /// that a blanket scan would flag. The narrow form is what a model reads
    /// as an instruction to emit a tool call, which is exactly the claim that
    /// has to be true.
    #[test]
    fn rules_only_tell_the_model_to_call_tools_that_exist() {
        let known: std::collections::HashSet<&str> = crate::local_agent::tools::Tool::ALL
            .iter()
            .map(|t| t.name())
            .collect();

        // Every rule text on both surfaces, not just the ones reaching the
        // prompt today — a rule moved into the prompt later carries its
        // tool names with it.
        let mut texts: Vec<(&str, &str)> = Vec::new();
        for r in crate::skill_rules::SCHEMA_RULES {
            texts.push((r.id, r.imperative));
        }
        for r in crate::skill_rules::INTERACTION_RULES {
            texts.push((r.id, r.imperative));
        }
        for r in crate::skill_rules::PROCEDURE_RULES {
            texts.push((r.id, r.imperative));
        }

        let mut bad: Vec<String> = Vec::new();
        for (id, text) in texts {
            let words: Vec<&str> = text.split_whitespace().collect();
            for pair in words.windows(2) {
                let verb = pair[0].trim_matches(|c: char| !c.is_alphanumeric());
                if !verb.eq_ignore_ascii_case("call") && !verb.eq_ignore_ascii_case("calling") {
                    continue;
                }
                // A verb that ends its sentence ("…before calling. field_values
                // is…") has no object in the next one.
                if pair[0].ends_with(['.', '!', '?']) {
                    continue;
                }
                // Tool names reach here bare, backticked, followed by an
                // argument list, or possessive ("get_node's"). Trim the
                // leading punctuation, then cut at the first character that
                // cannot appear in an identifier — which covers `(`, `'` and
                // anything else a future rewording introduces, rather than
                // enumerating separators one at a time.
                let candidate =
                    pair[1].trim_start_matches(|c: char| !c.is_alphanumeric() && c != '_');
                let candidate = candidate
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .map_or(candidate, |end| &candidate[..end]);
                // Only underscored identifiers are tool-name shaped; this is
                // what keeps ordinary prose ("call the", "call is") out.
                if !candidate.contains('_') {
                    continue;
                }
                if !known.contains(candidate) {
                    bad.push(format!("{id} says to call {candidate:?}"));
                }
            }
        }

        assert!(
            bad.is_empty(),
            "these rules instruct the model to call tools that do not exist on the local \
             agent's surface: {}. A model told to call a missing tool either wastes a turn \
             on a hard error or treats the instruction as an unsatisfiable precondition and \
             declines the operation outright. Use a real name from Tool::ALL, or reword so \
             the rule does not name a tool call.",
            bad.join("; ")
        );
    }

    /// The prompt guidance tells the model to reach for `add_field_values`,
    /// but a model only emits a parameter its tool schema declares — so the
    /// guidance is inert unless `update_schema`'s schema actually advertises
    /// it. That declaration was missing entirely until the guidance landed,
    /// which is the exact failure this pins: the Schema Creation body and
    /// the tool schema are edited in different files, and a rule pointing at
    /// an undeclared parameter reads as working guidance right up until the
    /// model can't act on it.
    ///
    /// The prompt-assembly golden also covers this, but only as a byproduct
    /// of snapshotting the whole tool surface — a regeneration accepts any
    /// diff put in front of it, so it records the change rather than
    /// defending the property.
    #[test]
    fn update_schema_tool_schema_declares_add_field_values() {
        let params = crate::local_agent::tools::Tool::UpdateSchema
            .definition()
            .parameters_schema;
        let add_field_values = params
            .get("properties")
            .and_then(|p| p.get("add_field_values"))
            .expect(
                "update_schema's tool schema must declare add_field_values — without it the \
                 model is never told the parameter exists, and the prompt guidance steering \
                 it there cannot be acted on",
            );

        let item_props = add_field_values
            .get("items")
            .and_then(|i| i.get("properties"))
            .expect("add_field_values items must declare properties");
        for key in ["field", "values"] {
            assert!(
                item_props.get(key).is_some(),
                "add_field_values items must declare {key:?} — it is required by \
                 FieldValueAddition, which also denies unknown fields"
            );
        }

        let desc = add_field_values
            .get("description")
            .and_then(|d| d.as_str())
            .expect("add_field_values must carry a description");
        assert!(
            desc.contains("NOT add_fields"),
            "add_field_values' description must distinguish it from add_fields — that \
             confusion is the whole reason the parameter needs guidance, got: {desc:?}"
        );
        assert!(
            desc.contains("extensible: true"),
            "add_field_values' description must state the extensible gate, got: {desc:?}"
        );
    }

    /// The worked example that replaced Schema Creation's inline "EXAMPLE —
    /// Customer schema" block now lives on `create_schema`'s tool
    /// description (ADR-064 rule 1 / Finding 2). Pins its presence and its
    /// dev-workflow domain, so a future edit can't silently drop it or drift
    /// back to a business-domain example.
    #[test]
    fn create_schema_tool_description_keeps_dev_domain_worked_example() {
        let desc = crate::local_agent::tools::Tool::CreateSchema
            .definition()
            .description;
        assert!(
            desc.contains("Example call:") && desc.contains("\"coreValues\""),
            "create_schema's description must keep a worked example with a coreValues enum, got: {desc:?}"
        );
        assert!(
            desc.contains("Ticket") && desc.contains("ready_for_dev"),
            "create_schema's worked example must be dev-workflow domain (Ticket/status enum), got: {desc:?}"
        );
        for business_word in ["Invoice", "Customer", "Product"] {
            assert!(
                !desc.contains(business_word),
                "create_schema's description regressed to a business-domain example: found {business_word:?}"
            );
        }
    }

    /// Schema Creation's description must lead with the natural phrasing users
    /// actually use for wanting a new kind of thing tracked, not only technical
    /// schema vocabulary.
    ///
    /// Agent-matrix scenario 3 traced "I want to keep a record of the equipment
    /// my team checks out..." to semantic retrieval never surfacing this skill
    /// in the top-3 candidates — the description was a keyword list ("new
    /// type", "create schema") that this kind of request doesn't lexically
    /// match, so `create_schema` was unreachable and the model fell back to a
    /// bare `create_node` or split the request across two schemas trying to
    /// recover. This test can't validate retrieval outcome (that needs the
    /// real embedding model — see `bun run eval:agent`), but it pins the
    /// wording itself against an accidental future trim or revert, which
    /// would silently regress scenario 3 with no other signal in `cargo test`
    /// or `bun run test:all`.
    #[test]
    fn schema_creation_use_for_covers_natural_tracking_phrasing() {
        let seeds = seed_skill_nodes();
        let schema_skill = seeds
            .iter()
            .find(|s| s.title == "Schema Creation")
            .expect("Schema Creation skill must exist");
        let description = tmpl_skill(schema_skill).use_for;

        let natural_phrases = ["keep track of", "log", "maintain records for"];
        assert!(
            natural_phrases.iter().any(|p| description.contains(p)),
            "Schema Creation description must contain at least one natural-language \
             tracking phrase ({natural_phrases:?}) alongside the technical keyword list, \
             or semantic retrieval will miss requests phrased like \
             'I want to keep a record of X' (agent-matrix scenario 3). Got: {description:?}"
        );
    }

    // -- Tool node seeding tests --------------------------------

    #[test]
    fn seed_tool_nodes_covers_all_registered_tools() {
        use crate::local_agent::tools::Tool;
        let tool_seeds = seed_tool_nodes();
        assert_eq!(
            tool_seeds.len(),
            Tool::ALL.len(),
            "seed_tool_nodes() must produce one node per Tool::ALL entry"
        );
    }

    #[test]
    fn seed_tool_nodes_have_required_properties() {
        for seed in seed_tool_nodes() {
            assert_eq!(seed.root_node_type, "tool-native");

            // Flat, bare field names: the write path moves each into the
            // bucket of the schema that declares it, `tool` or `tool-native`.
            let ns = &seed.root_properties;

            let handler = ns.get("handler").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                !handler.is_empty(),
                "Tool '{}' must have a handler key",
                seed.title
            );

            assert!(
                ns.get("source").is_none(),
                "Tool '{}' must not carry a source: its type says where it comes from",
                seed.title
            );

            let enabled = ns.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            assert!(
                enabled,
                "Built-in tool '{}' must be enabled=true",
                seed.title
            );

            assert!(
                ns.get("parameter_schema")
                    .map(|v| v.is_object())
                    .unwrap_or(false),
                "Tool '{}' must have a parameter_schema object",
                seed.title
            );

            let desc = ns.get("description").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                !desc.is_empty(),
                "Tool '{}' must have a non-empty description",
                seed.title
            );
        }
    }

    /// Built-in tools no `nodespace` command does the work of, each with the
    /// reason. A tool a seeded skill names must have a command or be here.
    const NO_CLI_EQUIVALENT: &[crate::local_agent::tools::Tool] = &[
        // Hands a question back to the user. An agent outside the app asks
        // the user itself: there is nothing to run.
        crate::local_agent::tools::Tool::RouteClarify,
        // Does three writes in one call (the task, its assignee link and its
        // `blocks` edge). The CLI form of the procedure gives those commands
        // one by one, so there is no single command to name.
        crate::local_agent::tools::Tool::RequestInput,
        // Writes the task, its brief, its checklist and its project link in
        // one call. The CLI form of the procedure gives those commands one
        // by one, so there is no single command to name.
        crate::local_agent::tools::Tool::CreateTask,
    ];

    /// Organization's rules tell the model to call `update_node` (add an
    /// existing node to a collection) and `create_node` (create with a
    /// collection path). The turn refuses a call to a tool it did not offer,
    /// so both must be on its whitelist, and it must stay in the mutating
    /// score band rather than moving to the destructive one.
    #[test]
    fn organization_whitelist_holds_the_tools_its_rules_call() {
        let tools = tmpl_tool_whitelist(
            &seed_skill_nodes()
                .into_iter()
                .find(|s| s.title == "Organization")
                .expect("Organization is seeded"),
        );
        for needed in ["update_node", "create_node"] {
            assert!(
                tools.iter().any(|t| t == needed),
                "Organization's rules call `{needed}` but its whitelist {tools:?} omits it"
            );
        }
        assert!(
            !tools
                .iter()
                .any(|t| crate::local_agent::tools::removes_user_data_tool(t)),
            "Organization must not become destructive: {tools:?}"
        );
    }

    /// Every built-in tool a seeded skill names, in its tool list or in its
    /// body, carries the CLI command an agent outside the app runs in its
    /// place. A fetch returns a skill's tools with their commands, and a tool
    /// with none is left out without a word, so a skill naming one would
    /// reach that agent with a step it cannot carry out.
    #[test]
    fn every_tool_a_seeded_skill_names_has_a_cli_command() {
        use crate::local_agent::tools::Tool;
        use nodespace_core::ops::skill_ops::names_identifier;

        for seed in skill_seeds() {
            let body = seed.template().markdown_content;
            for tool in Tool::ALL {
                let named =
                    seed.tools.contains(&tool.name()) || names_identifier(&body, tool.name());
                if !named || NO_CLI_EQUIVALENT.contains(tool) {
                    continue;
                }
                assert!(
                    tool.cli_command().is_some(),
                    "{:?} names `{}`, which has no CLI command: give it one in \
                     `Tool::cli_command`, or record why it has none in NO_CLI_EQUIVALENT",
                    seed.title,
                    tool.name()
                );
            }
        }
        for tool in NO_CLI_EQUIVALENT {
            assert_eq!(
                tool.cli_command(),
                None,
                "`{}` has a command, so it does not belong in NO_CLI_EQUIVALENT",
                tool.name()
            );
        }
    }

    /// A seeded tool's node records the tool's command, and a tool with none
    /// leaves the field unset. Each command is a `nodespace` command and
    /// subcommand with no arguments.
    #[test]
    fn seed_tool_nodes_record_each_tools_cli_command() {
        use crate::local_agent::tools::Tool;
        for seed in seed_tool_nodes() {
            let tool = Tool::from_name(&seed.title).expect("a seeded tool is in the registry");
            let stored = seed
                .root_properties
                .get("cli_command")
                .and_then(|v| v.as_str());
            assert_eq!(stored, tool.cli_command(), "{}", seed.title);
            if let Some(command) = stored {
                let words: Vec<&str> = command.split(' ').collect();
                assert_eq!(words[0], "nodespace", "{command}");
                assert!((2..=3).contains(&words.len()), "{command}");
                assert!(
                    words.iter().all(|w| !w.is_empty() && !w.starts_with('-')),
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn seed_tool_nodes_handler_keys_match_registry() {
        use crate::local_agent::tools::Tool;
        for seed in seed_tool_nodes() {
            let handler = seed
                .root_properties
                .get("handler")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            assert!(
                Tool::from_name(handler).is_some(),
                "Tool node '{}' has handler '{}' not in registry",
                seed.title,
                handler
            );
        }
    }

    #[test]
    fn seed_tool_nodes_produce_valid_prepared_nodes() {
        for seed in seed_tool_nodes() {
            let nodes = prepare_nodes_from_template(&seed)
                .unwrap_or_else(|e| panic!("Template '{}' failed: {:?}", seed.title, e));
            assert!(!nodes.is_empty(), "Tool '{}' produced no nodes", seed.title);
            let root = &nodes[0];
            assert_eq!(root.node_type, "tool-native");
        }
    }
}

#[cfg(test)]
mod full_seed_db_tests {
    use super::*;
    use crate::local_agent::tools::Tool;
    use crate::prompt_assembler::PromptAssembler;
    use nodespace_core::db::SqliteStore;
    use nodespace_core::markdown::prepare_nodes_from_template;
    use nodespace_core::services::NodeService;
    use std::sync::Arc;

    /// End-to-end regression for the missing-tools half of the seed bug.
    ///
    /// `seed_nodes_from_templates` inserts every template group with a single
    /// `?` error path: if any node fails validation, the whole remaining batch
    /// is aborted. Previously the `create_schema` tool node (the 6th tool) was
    /// rejected by the external-tool `parameter_schema` depth guard, which
    /// silently dropped it AND every tool seeded after it (update_schema,
    /// update_task_status, create_relationship, get_related_nodes,
    /// search_skills, delete_node, create_nodes_from_markdown). The model was
    /// then offered only the first 5 tools — no create_schema, no search_skills.
    ///
    /// This seeds exactly the way the daemon does (prompts + skills + tools in
    /// one batch) and asserts every registered tool lands in the DB.
    #[tokio::test]
    async fn full_daemon_seed_inserts_all_tool_nodes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("t.db");
        let mut store = Arc::new(SqliteStore::new(db).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());

        let prompts = PromptAssembler::seed_agent_guidance_nodes();
        let skills = seed_skill_nodes();
        let tools = seed_tool_nodes();
        let mut groups = Vec::new();
        for t in prompts.iter().chain(skills.iter()).chain(tools.iter()) {
            groups.push(prepare_nodes_from_template(t).expect("template expands"));
        }
        ns.seed_nodes_from_templates(groups)
            .await
            .expect("full daemon seed must succeed (no tool dropped by validation)");

        let q = nodespace_core::ops::node_ops::query_nodes(
            &ns,
            nodespace_core::ops::node_ops::QueryNodesInput {
                node_type: Some("tool".to_string()),
                limit: Some(256),
                offset: None,
                collection_id: None,
                collection: None,
                filters: None,
            },
        )
        .await
        .unwrap();
        let names: Vec<String> = q
            .nodes
            .iter()
            .filter_map(|n| n.get("content").and_then(|v| v.as_str()).map(String::from))
            .collect();

        assert_eq!(
            names.len(),
            Tool::ALL.len(),
            "all {} tool nodes should be seeded, got {:?}",
            Tool::ALL.len(),
            names
        );
        // The two tools the seed bug previously dropped must be present.
        assert!(
            names.iter().any(|n| n == "create_schema"),
            "create_schema must seed"
        );
        assert!(
            names.iter().any(|n| n == "search_skills"),
            "search_skills must seed"
        );
    }
}
