//! The ratchet: full struct literals of the core types, raw inserts into the
//! `node` table, raw reads of a stored task's properties bucket and SQL paths
//! to a task field, in test code outside the builders. A count may not rise
//! and may not fall without the recorded ceiling following it. A new literal,
//! raw read or path in a test fails this test; migrating one to its builder or
//! to `TaskProps` lowers the count, and this test then fails until the
//! recorded ceiling is lowered to match, so the gain cannot be spent again.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::scan::{all_kinds, scan_tree, KINDS, RAW_INSERT_KIND, TASK_PATH_KIND, TASK_READ_KIND};

fn ceiling_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("literal-ceiling.json")
}

fn packages_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("packages dir")
        .to_path_buf()
}

fn builder_for(kind: &str) -> &'static str {
    match kind {
        "Node" => "nodespace_test_builders::NodeBuilder",
        "CreateNodeRequest" => "nodespace_test_builders::CreateNodeRequestBuilder",
        "CreateNodeInput" => {
            "nodespace_core::ops::CreateNodeInput::builder (core) or nodespace_app_test_support::CreateNodeInputBuilder (app)"
        }
        "SchemaField" => "nodespace_test_builders::SchemaFieldBuilder",
        "SchemaNode" => "nodespace_test_builders::SchemaNodeBuilder",
        "TaskNode" => "nodespace_test_builders::TaskNodeBuilder",
        "TaskPropertyRead" | "TaskJsonPath" => "nodespace_test_builders::TaskProps",
        _ => "nodespace_test_builders::RawNodeInsert",
    }
}

fn read_ceilings() -> serde_json::Map<String, Value> {
    let text = std::fs::read_to_string(ceiling_file()).expect("literal-ceiling.json is readable");
    match serde_json::from_str::<Value>(&text).expect("literal-ceiling.json is JSON") {
        Value::Object(map) => map,
        other => panic!("literal-ceiling.json must be an object, found {other}"),
    }
}

/// Every kind has a numeric ceiling, and no ceiling names a kind the scan does
/// not count: a missing entry would let a kind grow without limit, a stray one
/// would be a limit nothing enforces.
#[test]
fn every_kind_has_a_numeric_ceiling() {
    let ceilings = read_ceilings();
    for kind in all_kinds() {
        let value = ceilings
            .get(kind)
            .unwrap_or_else(|| panic!("literal-ceiling.json has no ceiling for {kind}"));
        assert!(
            value.as_u64().is_some(),
            "the ceiling for {kind} must be a non-negative whole number, found {value}"
        );
    }
    for key in ceilings.keys() {
        assert!(
            all_kinds().contains(&key.as_str()),
            "literal-ceiling.json names {key}, which the scan does not count"
        );
    }
}

#[test]
fn literals_reads_and_paths_outside_the_builders_stay_at_the_ceiling() {
    let ceilings = read_ceilings();
    // This crate's own tests quote SQL and struct names as text to test the
    // scan itself; they are the scan's fixtures, not test code under the rule.
    let own_tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let result = scan_tree(&packages_dir(), &[own_tests]);
    assert!(
        result.unparsed.is_empty(),
        "the scan could not read these files, so its count would have a hole: {:?}",
        result.unparsed
    );

    let mut problems = Vec::new();
    for kind in all_kinds() {
        let ceiling = ceilings[kind].as_u64().expect("checked by the test above");
        let found = result.totals.get(kind).copied().unwrap_or(0);
        if found == ceiling {
            continue;
        }
        let mut sites: Vec<String> = result
            .per_file
            .iter()
            .filter_map(|(path, counts)| {
                counts.get(kind).map(|n| {
                    let rel = path.strip_prefix(packages_dir()).unwrap_or(path);
                    format!("    {} ({n})", rel.display())
                })
            })
            .collect();
        sites.sort();
        if found > ceiling {
            problems.push(format!(
                "{kind}: {found} sites in test code, ceiling {ceiling}. A test added one. \
                 Use {} instead of spelling the type, the bucket key or the path out. Files holding them:\n{}",
                builder_for(kind),
                sites.join("\n")
            ));
        } else {
            problems.push(format!(
                "{kind}: {found} sites in test code, ceiling {ceiling}. Sites were \
                 migrated to the builder or the accessor: lower \"{kind}\" to {found} in \
                 packages/test-builders/literal-ceiling.json so the gain holds."
            ));
        }
    }
    assert!(problems.is_empty(), "\n{}\n", problems.join("\n\n"));
}

/// The kinds the scan counts by type name are the ones the ceiling names, so
/// adding a type to one list and not the other fails here.
#[test]
fn the_scan_and_the_ceiling_name_the_same_kinds() {
    let mut scanned: Vec<&str> = KINDS.iter().map(|(k, _)| *k).collect();
    scanned.push(RAW_INSERT_KIND);
    scanned.push(TASK_READ_KIND);
    scanned.push(TASK_PATH_KIND);
    scanned.sort_unstable();
    let mut recorded: Vec<String> = read_ceilings().keys().cloned().collect();
    recorded.sort();
    assert_eq!(scanned, recorded);
}
