//! The gate: keeps the change log complete (ADR-104).
//!
//! It regenerates the snapshot and fails when
//!
//! - the committed `current.json` is not what the build generates;
//! - a difference between the latest release snapshot and the current one has
//!   no change-log entry covering it, or an entry names a path that did not
//!   change;
//! - the log or a committed snapshot is malformed or was edited by hand;
//! - a snapshot's shape level is not the one the change log gives it, or two
//!   releases with the same shape hash are at different levels;
//! - the committed release index (`releases.json`) is not the one the release
//!   snapshots give.
//!
//! The decision is a pure function of the file contents, so both directions
//! are tested without a build. `examples/shape_record.rs` reads the files and
//! calls it.

use serde_json::Value;

use super::change_log::{
    build_level, coverage, diff, floor_of_level, level_of_release, release_order, step_problems,
    validate, ChangeLog, StepRef, HIGHEST_UNRECORDED_LEVEL,
};
use super::snapshot::{canonical_pretty, shape_hash};

/// The files the gate reads.
pub struct Inputs<'a> {
    /// The snapshot each release shipped, by name, in any order.
    pub releases: Vec<(String, String)>,
    /// The committed snapshot of the working tree.
    pub current: &'a str,
    /// What the build generates now.
    pub generated: &'a str,
    /// The committed change log.
    pub change_log: &'a str,
    /// The committed release index, `releases.json`.
    pub index: &'a str,
    /// The upgrade steps this build carries.
    pub steps: &'a [StepRef],
}

/// The name of the snapshot a release history starts from. It is not a
/// release anyone installed, so the release index leaves it out.
pub const BASELINE: &str = "baseline";

/// The release index: each release's name, shape level, floor and shape hash,
/// oldest first, as canonical text. A build reads it to name the release a database
/// was made by and to place a database that stores no level. Derived from the
/// release snapshots, never edited by hand.
pub fn release_index(releases: &[(String, String)]) -> Result<String, String> {
    let mut sorted: Vec<&(String, String)> = releases
        .iter()
        .filter(|(name, _)| name != BASELINE)
        .collect();
    sorted.sort_by_key(|(name, _)| release_order(name));
    let mut entries = Vec::new();
    for (name, text) in sorted {
        let value: Value = serde_json::from_str(text)
            .map_err(|e| format!("snapshots/{name}.json does not parse: {e}"))?;
        entries.push(serde_json::json!({
            "name": name,
            "level": value["level"],
            "floor": value["floor"],
            "hash": value["hash"],
        }));
    }
    Ok(canonical_pretty(
        &serde_json::json!({ "releases": entries }),
    ))
}

/// Problems with one committed snapshot: not canonical text, or a hash that
/// does not match its content.
fn snapshot_problems(label: &str, text: &str) -> (Vec<String>, Option<Value>) {
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(e) => return (vec![format!("{label} does not parse: {e}")], None),
    };
    let mut problems = Vec::new();
    if canonical_pretty(&value) != text {
        problems.push(format!(
            "{label} is not in the generated form; it was edited by hand"
        ));
    }
    let recomputed = shape_hash(&value["tables"], &value["schemas"]);
    if value["hash"].as_str() != Some(recomputed.as_str()) {
        problems.push(format!("{label}: its hash does not match its content"));
    }
    (problems, Some(value))
}

/// The problems when a snapshot's `level` is not `expected`, or its `floor`
/// is not the floor of that level.
fn level_problem(label: &str, snapshot: &Value, expected: u32) -> Vec<String> {
    let mut problems = Vec::new();
    match snapshot["level"].as_u64() {
        Some(level) if level == u64::from(expected) => {}
        Some(level) => problems.push(format!(
            "{label} records shape level {level}, but the change log gives it level {expected}"
        )),
        None => problems.push(format!("{label} records no shape level")),
    }
    let floor = floor_of_level(expected);
    match snapshot["floor"].as_u64() {
        Some(found) if found == u64::from(floor) => {}
        Some(found) => problems.push(format!(
            "{label} records floor {found}, but a build at shape level {expected} has floor \
             {floor}"
        )),
        None => problems.push(format!("{label} records no floor")),
    }
    problems
}

/// Why `name` cannot name a release snapshot, if it cannot: three numbers
/// joined by dots, with no prefix, so it is also a safe file name.
pub fn release_name_problem(name: &str) -> Option<String> {
    let parts: Vec<&str> = name.split('.').collect();
    let numbers = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    (!numbers).then(|| format!("'{name}' is not a release name: use three numbers, like 0.3.10"))
}

/// Every problem that stops `name` from being recorded as a release: its own,
/// and any the record has now. A release keeps the current snapshot as the
/// next baseline, so it must not keep one with a change nobody classified.
pub fn check_release(inputs: &Inputs, name: &str) -> Vec<String> {
    let mut problems: Vec<String> = release_name_problem(name).into_iter().collect();
    problems.extend(check(inputs));
    problems
}

/// Every problem the gate finds; empty when it passes.
pub fn check(inputs: &Inputs) -> Vec<String> {
    let mut problems = Vec::new();

    if inputs.current != inputs.generated {
        problems.push(
            "shape-record/current.json is not what this build generates. Run \
             `bun run shape:gen` and commit it, then classify the difference in \
             shape-record/change-log.json"
                .to_string(),
        );
    }

    let log = match ChangeLog::parse(inputs.change_log) {
        Ok(log) => log,
        Err(e) => {
            problems.push(e);
            return problems;
        }
    };
    problems.extend(validate(&log));

    let mut releases = inputs.releases.clone();
    releases.sort_by_key(|(name, _)| release_order(name));
    let Some((baseline_name, baseline_text)) = releases.last() else {
        problems
            .push("shape-record/snapshots/ holds no release snapshot to measure from".to_string());
        return problems;
    };
    let mut level_of_hash: std::collections::BTreeMap<String, (String, u64)> =
        std::collections::BTreeMap::new();
    for (name, text) in &releases {
        let label = format!("snapshots/{name}.json");
        let (snapshot_problems, value) = snapshot_problems(&label, text);
        problems.extend(snapshot_problems);
        let Some(value) = value else { continue };
        let expected = level_of_release(&log, name);
        problems.extend(level_problem(&label, &value, expected));
        if let (Some(hash), Some(level)) = (
            value["hash"].as_str(),
            value["level"]
                .as_u64()
                .filter(|l| *l <= u64::from(HIGHEST_UNRECORDED_LEVEL)),
        ) {
            match level_of_hash.get(hash) {
                Some((other, other_level)) if *other_level != level => problems.push(format!(
                    "{label} has the same shape hash as snapshots/{other}.json but shape level \
                     {level}, not {other_level}: a database of that shape could not be placed"
                )),
                Some(_) => {}
                None => {
                    level_of_hash.insert(hash.to_string(), (name.clone(), level));
                }
            }
        }
    }
    let (current_problems, current) = snapshot_problems("current.json", inputs.current);
    problems.extend(current_problems);
    if let Some(current) = &current {
        problems.extend(level_problem("current.json", current, build_level(&log)));
    }
    problems.extend(step_problems(&log, inputs.steps));
    match release_index(&inputs.releases) {
        Ok(index) if index == inputs.index => {}
        Ok(_) => problems.push(
            "shape-record/releases.json is not the index the release snapshots give. Run \
             `bun run shape:gen` and commit it"
                .to_string(),
        ),
        Err(e) => problems.push(e),
    }
    let (Some(current), Ok(baseline)) = (current, serde_json::from_str::<Value>(baseline_text))
    else {
        return problems;
    };

    for entry in &log.entries {
        if !releases.iter().any(|(name, _)| *name == entry.after) {
            problems.push(format!(
                "entry '{}': measured from '{}', which is not a snapshot in shape-record/snapshots/",
                entry.id, entry.after
            ));
        }
    }

    let changed = diff(&baseline, &current);
    let entries: Vec<_> = log
        .entries
        .iter()
        .filter(|e| e.after == *baseline_name)
        .collect();
    let result = coverage(&changed, &entries);
    for path in result.uncovered {
        problems.push(format!(
            "{path} changed since snapshot '{baseline_name}' and no change-log entry covers it"
        ));
    }
    for (id, path) in result.stale {
        problems.push(format!(
            "entry '{id}' covers {path}, which did not change since snapshot '{baseline_name}' \
             (or is shallower than the unit a change is reported at)"
        ));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape_record::snapshot::{assemble, TableRow};
    use serde_json::json;

    fn snapshot_at(level: u32, columns: &[&str], seed_version: &str) -> String {
        let tables: Vec<TableRow> = vec![(
            "node".to_string(),
            columns.iter().map(|c| c.to_string()).collect(),
            false,
        )];
        canonical_pretty(&assemble(
            level,
            &tables,
            &[],
            json!({ "text": { "contentRole": "body", "participation": { "embedded": true } } }),
            json!({ "s1": { "key": "k", "configVersion": seed_version, "guidanceVersion": "g" } }),
        ))
    }

    fn snapshot(columns: &[&str], seed_version: &str) -> String {
        snapshot_at(0, columns, seed_version)
    }

    /// A log of `entries`, all measured from the baseline, each recording the
    /// level the log gives it.
    fn log(entries: Value) -> String {
        let mut entries = entries;
        let raises = entries
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| matches!(e["class"].as_str(), Some("migrate") | Some("rebuild")));
        for entry in entries.as_array_mut().into_iter().flatten() {
            entry["level"] = json!(u32::from(raises));
        }
        json!({ "entries": entries }).to_string()
    }

    fn entry(id: &str, area: &str, class: &str, covers: &[&str]) -> Value {
        let mut e = json!({
            "id": id, "after": "baseline", "covers": covers, "area": area,
            "class": class, "summary": "s", "userProducible": false
        });
        if area == "seeded_content" {
            e["seeded"] = json!({ "aspect": "config", "editedUsersAffected": true, "mustNotWaitForDecision": false });
        }
        if class == "migrate" {
            e["migrate"] = json!({ "affectedData": "rows", "transformation": "move" });
        }
        e
    }

    /// `text` with its level set to the build level `change_log` gives, so a
    /// test about another part of the record is not also about levels.
    fn at_build_level(text: &str, change_log: &str) -> String {
        let (Ok(mut value), Ok(log)) = (
            serde_json::from_str::<Value>(text),
            ChangeLog::parse(change_log),
        ) else {
            return text.to_string();
        };
        let level = build_level(&log);
        if value["level"] == json!(level) {
            return text.to_string();
        }
        value["level"] = json!(level);
        value["floor"] = json!(floor_of_level(level));
        canonical_pretty(&value)
    }

    fn run(current: &str, generated: &str, change_log: &str) -> Vec<String> {
        let releases = vec![("baseline".to_string(), snapshot(&["id"], "1"))];
        let index = release_index(&releases).unwrap();
        check(&Inputs {
            releases,
            current: &at_build_level(current, change_log),
            generated: &at_build_level(generated, change_log),
            change_log,
            index: &index,
            steps: &[],
        })
    }

    #[test]
    fn an_unchanged_shape_passes_with_an_empty_log() {
        let same = snapshot(&["id"], "1");
        assert_eq!(run(&same, &same, &log(json!([]))), Vec::<String>::new());
    }

    /// A change with no entry fails.
    #[test]
    fn a_table_change_without_an_entry_fails() {
        let changed = snapshot(&["id", "extra"], "1");
        let problems = run(&changed, &changed, &log(json!([])));
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("tables.node changed")),
            "{problems:?}"
        );
    }

    /// The same change with an entry passes.
    #[test]
    fn the_same_change_with_an_entry_passes() {
        let changed = snapshot(&["id", "extra"], "1");
        let covered = log(json!([entry(
            "add-extra",
            "table_shape",
            "refuse",
            &["tables.node"]
        )]));
        assert_eq!(run(&changed, &changed, &covered), Vec::<String>::new());
    }

    #[test]
    fn a_seeded_change_needs_an_entry_too() {
        let changed = snapshot(&["id"], "2");
        let problems = run(&changed, &changed, &log(json!([])));
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("seeded.s1.configVersion changed")),
            "{problems:?}"
        );
        let covered = log(json!([entry(
            "seed",
            "seeded_content",
            "reconcile",
            &["seeded.s1.configVersion"]
        )]));
        assert_eq!(run(&changed, &changed, &covered), Vec::<String>::new());
    }

    #[test]
    fn an_entry_for_a_path_that_did_not_change_fails() {
        let same = snapshot(&["id"], "1");
        let stale = log(json!([entry(
            "stale",
            "table_shape",
            "refuse",
            &["tables.node"]
        )]));
        let problems = run(&same, &same, &stale);
        assert!(
            problems.iter().any(|p| p.contains("did not change")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_current_snapshot_the_build_does_not_generate_fails() {
        let committed = snapshot(&["id"], "1");
        let generated = snapshot(&["id", "extra"], "1");
        let problems = run(&committed, &generated, &log(json!([])));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("not what this build generates")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_hand_edited_snapshot_fails() {
        let tampered = snapshot(&["id"], "1").replace("\"id\"", "\"identity\"");
        let problems = run(&tampered, &tampered, &log(json!([])));
        assert!(
            problems.iter().any(|p| p.contains("hash does not match")),
            "{problems:?}"
        );
        let reflowed = snapshot(&["id"], "1").replace('\n', "\n ");
        let problems = run(&reflowed, &reflowed, &log(json!([])));
        assert!(
            problems.iter().any(|p| p.contains("edited by hand")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_malformed_log_fails() {
        let same = snapshot(&["id"], "1");
        assert!(!run(&same, &same, "not json").is_empty());
        let bad = log(json!([entry("x", "core_schema", "migrate", &[])]));
        assert!(!run(&same, &same, &bad).is_empty());
    }

    #[test]
    fn entries_measured_from_an_older_snapshot_are_history() {
        let changed = snapshot(&["id", "extra"], "1");
        let mut old = entry("old", "table_shape", "refuse", &["tables.node"]);
        old["after"] = json!("0.1.0");
        let releases = vec![
            ("0.1.0".to_string(), snapshot(&["id"], "1")),
            ("0.2.0".to_string(), changed.clone()),
        ];
        let index = release_index(&releases).unwrap();
        let inputs = Inputs {
            releases,
            current: &changed,
            generated: &changed,
            change_log: &log(json!([old])),
            index: &index,
            steps: &[],
        };
        assert_eq!(check(&inputs), Vec::<String>::new());
    }

    #[test]
    fn the_latest_release_is_the_highest_version() {
        let early = snapshot(&["id"], "1");
        let late = snapshot(&["id", "extra"], "1");
        let releases = vec![
            ("0.10.0".to_string(), late.clone()),
            ("0.9.0".to_string(), early),
            ("baseline".to_string(), snapshot(&["x"], "1")),
        ];
        let index = release_index(&releases).unwrap();
        let inputs = Inputs {
            releases,
            current: &late,
            generated: &late,
            change_log: &log(json!([])),
            index: &index,
            steps: &[],
        };
        assert_eq!(check(&inputs), Vec::<String>::new());
    }

    #[test]
    fn no_release_snapshot_fails() {
        let same = snapshot(&["id"], "1");
        let problems = check(&Inputs {
            releases: vec![],
            current: &same,
            generated: &same,
            change_log: &log(json!([])),
            index: &release_index(&[]).unwrap(),
            steps: &[],
        });
        assert!(
            problems.iter().any(|p| p.contains("no release snapshot")),
            "{problems:?}"
        );
    }

    /// Flipping a registry entry (a type's participation or content role)
    /// changes the snapshot, and the check demands an entry for it.
    #[test]
    fn flipping_a_registry_entry_demands_an_entry() {
        let base = snapshot(&["id"], "1");
        for (from, to, path) in [
            (
                "\"embedded\": true",
                "\"embedded\": false",
                "registry.text.participation",
            ),
            (
                "\"contentRole\": \"body\"",
                "\"contentRole\": \"name\"",
                "registry.text.contentRole",
            ),
        ] {
            assert!(base.contains(from), "{from}");
            let mut value: Value = serde_json::from_str(&base.replace(from, to)).unwrap();
            value["hash"] = serde_json::from_str::<Value>(&base).unwrap()["hash"].clone();
            let flipped = canonical_pretty(&value);
            let problems = run(&flipped, &flipped, &log(json!([])));
            assert!(
                problems
                    .iter()
                    .any(|p| p.starts_with(&format!("{path} changed"))),
                "{path}: {problems:?}"
            );
            let covered = log(json!([entry("flip", "core_schema", "migrate", &[path])]));
            assert_eq!(
                run(&flipped, &flipped, &covered),
                Vec::<String>::new(),
                "{path}"
            );
        }
    }

    #[test]
    fn a_release_name_is_three_numbers() {
        for good in ["0.3.10", "1.0.0", "10.20.30"] {
            assert!(release_name_problem(good).is_none(), "{good}");
        }
        for bad in [
            "v0.3.10",
            "0.3",
            "0.3.10.1",
            "../0.3.10",
            "0.3.x",
            "",
            "0.3.10/../x",
            "baseline",
            " 0.3.10",
            "0.3.-1",
        ] {
            assert!(release_name_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn a_release_is_refused_while_the_record_is_out_of_step() {
        let changed = snapshot(&["id", "extra"], "1");
        let releases = vec![("baseline".to_string(), snapshot(&["id"], "1"))];
        let index = release_index(&releases).unwrap();
        let inputs = |log: &str| {
            check_release(
                &Inputs {
                    releases: releases.clone(),
                    current: &changed,
                    generated: &changed,
                    change_log: log,
                    index: &index,
                    steps: &[],
                },
                "0.4.0",
            )
        };
        let problems = inputs(&log(json!([])));
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("tables.node changed")),
            "{problems:?}"
        );
        let covered = log(json!([entry(
            "add-extra",
            "table_shape",
            "refuse",
            &["tables.node"]
        )]));
        assert_eq!(inputs(&covered), Vec::<String>::new());
    }

    #[test]
    fn a_release_with_a_bad_name_is_refused_even_when_in_step() {
        let same = snapshot(&["id"], "1");
        let problems = check_release(
            &Inputs {
                releases: vec![("baseline".to_string(), same.clone())],
                current: &same,
                generated: &same,
                change_log: &log(json!([])),
                index: &release_index(&[]).unwrap(),
                steps: &[],
            },
            "../x",
        );
        assert!(!problems.is_empty());
    }

    /// A snapshot whose floor is not the floor of its level fails, and the
    /// release index carries each release's floor.
    #[test]
    fn a_snapshot_off_its_floor_fails() {
        let mut migrate = entry("move", "table_shape", "migrate", &["tables.node"]);
        migrate["after"] = json!("0.1.0");
        let change_log = log(json!([migrate]));
        let check_with = |floor: u32| {
            let mut second: Value =
                serde_json::from_str(&snapshot_at(1, &["id", "x"], "1")).unwrap();
            second["floor"] = json!(floor);
            let releases = vec![
                ("0.1.0".to_string(), snapshot_at(0, &["id"], "1")),
                ("0.2.0".to_string(), canonical_pretty(&second)),
            ];
            let index = release_index(&releases).unwrap();
            let current = snapshot_at(1, &["id", "x"], "1");
            let problems = check(&Inputs {
                releases,
                current: &current,
                generated: &current,
                change_log: &change_log,
                index: &index,
                steps: &[],
            });
            (problems, index)
        };
        let (problems, index) = check_with(1);
        assert_eq!(problems, Vec::<String>::new());
        let parsed: Value = serde_json::from_str(&index).unwrap();
        assert_eq!(parsed["releases"][1]["floor"], 1);
        let (problems, _) = check_with(0);
        assert!(
            problems.iter().any(|p| {
                p == "snapshots/0.2.0.json records floor 0, but a build at shape level 1 has floor 1"
            }),
            "{problems:?}"
        );
    }

    /// The gate checks the build's upgrade steps against the change log.
    #[test]
    fn the_gate_checks_the_upgrade_steps() {
        let problems = check(&Inputs {
            releases: vec![("baseline".to_string(), snapshot(&["id"], "1"))],
            current: &snapshot(&["id"], "1"),
            generated: &snapshot(&["id"], "1"),
            change_log: &log(json!([])),
            index: &release_index(&[("baseline".to_string(), snapshot(&["id"], "1"))]).unwrap(),
            steps: &[StepRef {
                level: 1,
                entries: vec!["nothing".to_string()],
            }],
        });
        assert!(
            problems
                .iter()
                .any(|p| p == "upgrade step 1 is above the build's shape level 0"),
            "{problems:?}"
        );
    }

    /// A release snapshot whose level is not the one the change log gives
    /// that release fails, and so does `current.json` off the build level.
    #[test]
    fn a_snapshot_off_its_level_fails() {
        let mut migrate = entry("move", "table_shape", "migrate", &["tables.node"]);
        migrate["after"] = json!("0.1.0");
        let change_log = log(json!([migrate]));
        let check_with = |second_level: u32, current_level: u32| {
            let releases = vec![
                ("0.1.0".to_string(), snapshot_at(0, &["id"], "1")),
                (
                    "0.2.0".to_string(),
                    snapshot_at(second_level, &["id", "x"], "1"),
                ),
            ];
            let index = release_index(&releases).unwrap();
            let current = snapshot_at(current_level, &["id", "x"], "1");
            check(&Inputs {
                releases,
                current: &current,
                generated: &current,
                change_log: &change_log,
                index: &index,
                steps: &[],
            })
        };
        assert_eq!(check_with(1, 1), Vec::<String>::new());
        let problems = check_with(0, 1);
        assert!(
            problems.iter().any(|p| {
                p
                == "snapshots/0.2.0.json records shape level 0, but the change log gives it level 1"
            }),
            "{problems:?}"
        );
        let problems = check_with(1, 2);
        assert!(
            problems
                .iter()
                .any(|p| p
                    == "current.json records shape level 2, but the change log gives it level 1"),
            "{problems:?}"
        );
    }

    /// Above the highest level a database without a stored level can be at,
    /// two releases may share a shape hash: a change that moves data without
    /// changing the shape raises the level and keeps the hash.
    #[test]
    fn recorded_levels_may_share_a_hash() {
        let entries: Vec<Value> = ["0.1.0", "0.2.0", "0.3.0", "0.4.0"]
            .iter()
            .map(|after| {
                let mut migrate = entry(&format!("after-{after}"), "wire_tooling", "migrate", &[]);
                migrate["after"] = json!(after);
                migrate
            })
            .collect();
        let change_log = log(json!(entries));
        let releases = vec![
            ("0.1.0".to_string(), snapshot_at(0, &["id"], "1")),
            ("0.2.0".to_string(), snapshot_at(1, &["id", "a"], "1")),
            ("0.3.0".to_string(), snapshot_at(2, &["id", "b"], "1")),
            ("0.4.0".to_string(), snapshot_at(3, &["id", "c"], "1")),
            ("0.5.0".to_string(), snapshot_at(4, &["id", "c"], "1")),
        ];
        let index = release_index(&releases).unwrap();
        let current = snapshot_at(4, &["id", "c"], "1");
        let problems = check(&Inputs {
            releases,
            current: &current,
            generated: &current,
            change_log: &change_log,
            index: &index,
            steps: &[],
        });
        assert!(
            !problems.iter().any(|p| p.contains("same shape hash")),
            "{problems:?}"
        );
    }

    /// Two releases with the same shape hash at different levels, at or below
    /// the highest level a database without a stored level can be at, fail: a
    /// database of that shape could be placed at either.
    #[test]
    fn one_hash_at_two_levels_fails() {
        let mut migrate = entry("move", "wire_tooling", "migrate", &[]);
        migrate["after"] = json!("0.1.0");
        let change_log = log(json!([migrate]));
        let same_shape = snapshot_at(1, &["id"], "1");
        let releases = vec![
            ("0.1.0".to_string(), snapshot_at(0, &["id"], "1")),
            ("0.2.0".to_string(), same_shape.clone()),
        ];
        let index = release_index(&releases).unwrap();
        let problems = check(&Inputs {
            releases,
            current: &same_shape,
            generated: &same_shape,
            change_log: &change_log,
            index: &index,
            steps: &[],
        });
        assert!(
            problems
                .iter()
                .any(|p| p.contains("has the same shape hash as snapshots/0.1.0.json")),
            "{problems:?}"
        );
    }

    /// The committed release index must be the one the snapshots give; the
    /// baseline is not a release and is left out of it.
    #[test]
    fn a_stale_release_index_fails() {
        let releases = vec![
            ("baseline".to_string(), snapshot(&["id"], "1")),
            ("0.1.0".to_string(), snapshot(&["id"], "1")),
        ];
        let index = release_index(&releases).unwrap();
        let parsed: Value = serde_json::from_str(&index).unwrap();
        assert_eq!(parsed["releases"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["releases"][0]["name"], "0.1.0");
        assert_eq!(parsed["releases"][0]["level"], 0);
        let current = snapshot(&["id"], "1");
        let run_with = |index: &str| {
            check(&Inputs {
                releases: releases.clone(),
                current: &current,
                generated: &current,
                change_log: &log(json!([])),
                index,
                steps: &[],
            })
        };
        assert_eq!(run_with(&index), Vec::<String>::new());
        let stale = release_index(&releases[..1]).unwrap();
        let problems = run_with(&stale);
        assert!(
            problems
                .iter()
                .any(|p| p.contains("releases.json is not the index")),
            "{problems:?}"
        );
    }
}
