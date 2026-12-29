//! The scan counts what it says it counts, and its blind spots are pinned so
//! a change that closes or opens one is a visible decision.

use std::fs;
use std::path::Path;

use crate::scan::{raw_node_inserts_in, scan_tree};

/// The totals for a one-file tree holding `source` at `rel`.
fn scan_one(rel: &str, source: &str) -> std::collections::BTreeMap<&'static str, u64> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, source).unwrap();
    let result = scan_tree(dir.path(), &[]);
    assert!(result.unparsed.is_empty(), "{:?}", result.unparsed);
    result.totals
}

const FULL_NODE: &str = "Node { id: a, node_type: b, content: c }";

fn count(totals: &std::collections::BTreeMap<&'static str, u64>, kind: &str) -> u64 {
    totals.get(kind).copied().unwrap_or(0)
}

#[test]
fn a_full_literal_in_a_cfg_test_module_counts() {
    let src = format!("#[cfg(test)] mod t {{ fn f() {{ let _ = {FULL_NODE}; }} }}");
    assert_eq!(count(&scan_one("src/a.rs", &src), "Node"), 1);
}

#[test]
fn a_full_literal_in_production_code_does_not_count() {
    let src = format!("fn f() {{ let _ = {FULL_NODE}; }}");
    assert_eq!(count(&scan_one("src/a.rs", &src), "Node"), 0);
}

#[test]
fn a_cfg_not_test_module_does_not_count() {
    let src = format!("#[cfg(not(test))] mod t {{ fn f() {{ let _ = {FULL_NODE}; }} }}");
    assert_eq!(count(&scan_one("src/a.rs", &src), "Node"), 0);
}

#[test]
fn a_test_function_counts_and_so_does_a_tokio_test() {
    let src = format!(
        "#[test] fn a() {{ let _ = {FULL_NODE}; }}\n#[tokio::test] async fn b() {{ let _ = {FULL_NODE}; }}"
    );
    assert_eq!(count(&scan_one("src/a.rs", &src), "Node"), 2);
}

#[test]
fn every_file_under_a_tests_directory_is_test_code() {
    let src = format!("fn helper() {{ let _ = {FULL_NODE}; }}");
    assert_eq!(count(&scan_one("pkg/tests/it/a.rs", &src), "Node"), 1);
}

#[test]
fn a_literal_with_a_base_is_not_a_full_literal() {
    let src = "#[cfg(test)] mod t { fn f() { let _ = Node { id: a, ..base }; let _ = SchemaField { name: n, ..Default::default() }; } }";
    let totals = scan_one("src/a.rs", src);
    assert_eq!(count(&totals, "Node"), 0);
    assert_eq!(count(&totals, "SchemaField"), 0);
}

#[test]
fn every_tracked_type_is_counted_under_its_own_kind() {
    let src = "#[cfg(test)] mod t { fn f() {
        let _ = NodeEnvelope { a: 1 };
        let _ = nodespace_proto::nodespace::CreateNodeRequest { a: 1 };
        let _ = CreateNodeInput { a: 1 };
        let _ = SchemaField { a: 1 };
        let _ = SchemaNode { a: 1 };
        let _ = TaskNode { a: 1 };
        let _ = OtherThing { a: 1 };
    } }";
    let totals = scan_one("src/a.rs", src);
    for kind in [
        "Node",
        "CreateNodeRequest",
        "CreateNodeInput",
        "SchemaField",
        "SchemaNode",
        "TaskNode",
    ] {
        assert_eq!(count(&totals, kind), 1, "{kind}");
    }
}

#[test]
fn a_literal_among_the_arguments_of_a_common_macro_counts() {
    let src = format!(
        "#[test] fn a() {{ assert_eq!(x, {FULL_NODE}); let _ = vec![{FULL_NODE}, {FULL_NODE}]; }}"
    );
    assert_eq!(count(&scan_one("src/a.rs", &src), "Node"), 3);
}

/// BLIND SPOT, pinned: a macro whose body is not a comma-separated expression
/// list hides the literal inside it. If the scan learns to read these, this
/// test fails and the ceiling must be re-measured.
#[test]
fn a_literal_inside_a_macro_with_arms_is_not_seen() {
    let src = format!(
        "#[test] fn a() {{ my_macro! {{ one => {FULL_NODE} }} let _ = vec![{FULL_NODE}; 3]; }}"
    );
    assert_eq!(count(&scan_one("src/a.rs", &src), "Node"), 0);
}

#[test]
fn an_enum_variant_named_like_a_type_is_not_counted() {
    let src = "#[test] fn a() { let _ = DeepLink::Node { id: 1 }; let _ = nodespace_types::Node { id: 1 }; }";
    assert_eq!(count(&scan_one("src/a.rs", src), "Node"), 1);
}

/// BLIND SPOT, pinned: types are matched by name, so a different type that
/// happens to be called `Node` counts, and a renamed import does not.
#[test]
fn types_are_matched_by_name_not_by_resolution() {
    let src = "#[test] fn a() { let _ = other::Node { a: 1 }; let _ = Renamed { a: 1 }; }\nuse nodespace_types::Node as Renamed;";
    assert_eq!(count(&scan_one("src/a.rs", src), "Node"), 1);
}

#[test]
fn a_cfg_test_out_of_line_module_makes_its_whole_file_test_code() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/sub")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "#[cfg(test)] mod helper_tests;\nmod plain;\nmod sub;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/helper_tests.rs"),
        format!("fn h() {{ let _ = {FULL_NODE}; }}\nmod nested;"),
    )
    .unwrap();
    fs::write(
        root.join("src/helper_tests/nested.rs"),
        format!("fn h() {{ let _ = {FULL_NODE}; }}"),
    )
    .ok();
    fs::create_dir_all(root.join("src/helper_tests")).unwrap();
    fs::write(
        root.join("src/helper_tests/nested.rs"),
        format!("fn h() {{ let _ = {FULL_NODE}; }}"),
    )
    .unwrap();
    fs::write(
        root.join("src/plain.rs"),
        format!("fn h() {{ let _ = {FULL_NODE}; }}"),
    )
    .unwrap();
    fs::write(root.join("src/sub/mod.rs"), "#[cfg(test)]\nmod tests;\n").unwrap();
    fs::write(
        root.join("src/sub/tests.rs"),
        format!("fn h() {{ let _ = {FULL_NODE}; }}"),
    )
    .unwrap();
    let result = scan_tree(root, &[]);
    // helper_tests.rs, its nested module and sub/tests.rs count; plain.rs is production.
    assert_eq!(count(&result.totals, "Node"), 3);
    assert!(!result
        .per_file
        .contains_key(Path::new(&root.join("src/plain.rs"))));
}

#[test]
fn a_file_with_an_inner_cfg_test_is_test_code() {
    let src = format!("#![cfg(test)]\nfn h() {{ let _ = {FULL_NODE}; }}");
    assert_eq!(count(&scan_one("src/a.rs", &src), "Node"), 1);
}

#[test]
fn raw_node_inserts_are_found_in_any_case_and_spacing() {
    assert_eq!(raw_node_inserts_in("INSERT INTO node (id) VALUES (1)"), 1);
    assert_eq!(
        raw_node_inserts_in("insert   into\n  node(id) values (1)"),
        1
    );
    assert_eq!(
        raw_node_inserts_in("INSERT OR REPLACE INTO node (id) VALUES (1)"),
        1
    );
    assert_eq!(
        raw_node_inserts_in("INSERT INTO node (a) VALUES (1); INSERT INTO node (a) VALUES (2)"),
        2
    );
}

#[test]
fn inserts_into_other_tables_are_not_node_inserts() {
    assert_eq!(
        raw_node_inserts_in("INSERT INTO relationship (id) VALUES (1)"),
        0
    );
    assert_eq!(
        raw_node_inserts_in("INSERT INTO node_embedding (id) VALUES (1)"),
        0
    );
    assert_eq!(raw_node_inserts_in("SELECT * FROM node"), 0);
}

#[test]
fn a_raw_insert_in_test_code_counts_and_one_in_a_doc_comment_does_not() {
    let src = "/// INSERT INTO node (id) VALUES (1)\n#[test] fn a() { run(\"INSERT INTO node (id) VALUES (1)\"); }";
    assert_eq!(count(&scan_one("src/a.rs", src), "RawNodeInsert"), 1);
    // BLIND SPOT, pinned: SQL put together at run time is not seen.
    let built = "#[test] fn a() { run(&format!(\"INSERT INTO {} (id) VALUES (1)\", t)); }";
    assert_eq!(count(&scan_one("src/a.rs", built), "RawNodeInsert"), 0);
}

#[test]
fn a_literal_in_a_test_support_crate_counts_even_outside_cfg_test() {
    let src = format!("pub fn helper() {{ let _ = {FULL_NODE}; }}");
    assert_eq!(
        count(&scan_one("pkg/test-support/src/lib.rs", &src), "Node"),
        1
    );
    // The same file elsewhere is production code.
    assert_eq!(count(&scan_one("pkg/support/src/lib.rs", &src), "Node"), 0);
}

#[test]
fn the_literal_inside_a_builder_impl_is_not_counted_but_one_beside_it_is() {
    let src = format!(
        "impl NodeBuilder {{ pub fn build(self) -> Node {{ {FULL_NODE} }} }}\npub fn helper() {{ let _ = {FULL_NODE}; }}"
    );
    let totals = scan_one("pkg/test-support/src/lib.rs", &src);
    assert_eq!(count(&totals, "Node"), 1);
}

#[test]
fn a_builder_named_impl_outside_the_builder_homes_is_counted() {
    let src = format!("impl HideBuilder {{ pub fn build(self) -> Node {{ {FULL_NODE} }} }}");
    // Under a tests directory, and under a test-support-less crate in a
    // cfg(test) module: the name alone does not exempt it.
    assert_eq!(count(&scan_one("pkg/tests/it/hide.rs", &src), "Node"), 1);
    let in_module = format!("#[cfg(test)] mod t {{ {src} }}");
    assert_eq!(count(&scan_one("pkg/src/lib.rs", &in_module), "Node"), 1);
    // A sibling crate whose name merely contains the home's name is not a home.
    assert_eq!(
        count(&scan_one("test-builders-extra/tests/it/a.rs", &src), "Node"),
        1
    );
    assert_eq!(
        count(&scan_one("test-builders/tests/it/a.rs", &src), "Node"),
        1
    );
}

#[test]
fn a_builder_impl_in_each_builder_home_is_not_counted() {
    let src = format!(
        "#[cfg(test)] mod t {{ impl NodeBuilder {{ fn build(self) -> Node {{ {FULL_NODE} }} }} }}"
    );
    for rel in [
        "test-builders/src/node.rs",
        "desktop-app/app-lib/test-support/src/lib.rs",
        "core/src/ops/node_ops.rs",
    ] {
        assert_eq!(count(&scan_one(rel, &src), "Node"), 0, "{rel}");
    }
    assert_eq!(count(&scan_one("core/src/ops/other.rs", &src), "Node"), 1);
}
