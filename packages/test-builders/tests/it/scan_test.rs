//! The scan counts what it says it counts, and its blind spots are pinned so
//! a change that closes or opens one is a visible decision.

use std::fs;
use std::path::Path;

use crate::scan::{raw_node_inserts_in, scan_tree, task_paths_in};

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
    let totals = scan_one("desktop-app/app-lib/test-support/src/lib.rs", &src);
    assert_eq!(count(&totals, "Node"), 1);
}

#[test]
fn a_builder_named_impl_outside_the_builder_homes_is_counted() {
    let hidden = format!("impl HideBuilder {{ pub fn build(self) -> Node {{ {FULL_NODE} }} }}");
    // Wrapped as test code, so a file that is not itself a test file counts it.
    let src = format!("#[cfg(test)] mod t {{ {hidden} }}");
    for rel in [
        "pkg/tests/it/hide.rs",
        "core/tests/test-support/a.rs",
        "x/test-support/src/a.rs",
        "x/core/src/ops/node_ops.rs",
        "core/src/ops/other.rs",
        "x/test-builders/src/a.rs",
        "test-builders/tests/it/a.rs",
        "test-builders-extra/src/a.rs",
        "desktop-app/test-support/src/a.rs",
    ] {
        assert_eq!(count(&scan_one(rel, &src), "Node"), 1, "{rel}");
    }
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
}

const READ: &str = "TaskPropertyRead";
const PATH: &str = "TaskJsonPath";

fn in_test(body: &str) -> String {
    format!("#[cfg(test)] mod t {{ fn f() {{ {body} }} }}")
}

#[test]
fn indexing_by_the_task_key_counts_once_per_index_read_or_written() {
    let src = in_test(
        r#"let a = node.properties["task"]["status"]; props["task"] = json!(1); let b = &x["task"];"#,
    );
    assert_eq!(count(&scan_one("src/a.rs", &src), READ), 3);
    // Other keys, and an array that merely holds the word, are not reads.
    let other = in_test(
        r#"let a = node.properties["issue"]["status"]; let b = ["task"]; let c = &["task"];"#,
    );
    assert_eq!(count(&scan_one("src/a.rs", &other), READ), 0);
}

#[test]
fn a_read_inside_an_assertion_macro_counts() {
    let src = in_test(r#"assert_eq!(node.properties["task"]["status"], "open", "msg");"#);
    assert_eq!(count(&scan_one("src/a.rs", &src), READ), 1);
}

#[test]
fn get_and_pointer_count_only_on_a_node_properties_receiver_or_a_task_pointer() {
    let src = in_test(
        r#"node.properties.get("task"); out["properties"].get("task"); node.properties.get_mut("task");
           v.pointer("/task/status"); v.pointer_mut("/task"); v.pointer("/task/a/b");"#,
    );
    assert_eq!(count(&scan_one("src/a.rs", &src), READ), 6);
    // `get("task")` on anything else (a registry, a map) and a pointer to a
    // different bucket are not task reads.
    let other = in_test(
        r#"registry.get("task"); map.get("task"); node.properties.get("issue"); v.pointer("/issue/status"); v.pointer("/task_queue/x");"#,
    );
    assert_eq!(count(&scan_one("src/a.rs", &other), READ), 0);
}

#[test]
fn a_raw_read_in_production_code_does_not_count() {
    let src = r#"fn f() { let _ = node.properties["task"]["status"]; run("json_extract(properties, '$.task.status')"); }"#;
    let totals = scan_one("src/a.rs", src);
    assert_eq!(count(&totals, READ), 0);
    assert_eq!(count(&totals, PATH), 0);
}

#[test]
fn a_read_through_the_accessor_counts_for_nothing() {
    let src = in_test(
        r#"assert_eq!(TaskProps::of(&node).status(), Some("open")); let p = TaskProps::json_path("status"); let q = TaskProps::json_extract("status");"#,
    );
    let totals = scan_one("src/a.rs", &src);
    assert_eq!(count(&totals, READ), 0);
    assert_eq!(count(&totals, PATH), 0);
}

#[test]
fn a_path_to_a_task_field_counts_per_occurrence_in_a_string() {
    assert_eq!(
        task_paths_in("json_extract(properties, '$.task.status') = 'open'"),
        1
    );
    assert_eq!(task_paths_in("'$.task.due_date' and '$.task.priority'"), 2);
    assert_eq!(task_paths_in("json_extract(properties, '$.task')"), 1);
    assert_eq!(task_paths_in("$.task"), 1);
    assert_eq!(task_paths_in("$.task[0]"), 1);
    assert_eq!(task_paths_in("$.\"task\".status"), 1);
    assert_eq!(task_paths_in("$.task.repository.url"), 1);
    // Another bucket, or a longer name that starts with the word.
    assert_eq!(
        task_paths_in("$.issue.status $.project.status $.task_queue $.tasks.x $.task-x"),
        0
    );
    assert_eq!(task_paths_in("SELECT status FROM task"), 0);
}

#[test]
fn a_task_path_in_test_code_counts_even_without_json_extract_and_not_in_a_doc_comment() {
    let src = "/// '$.task.status' in a doc\n#[test] fn a() { run(\"->> '$.task.status'\"); assert_eq!(p, \"$.task.status\"); }";
    assert_eq!(count(&scan_one("src/a.rs", src), PATH), 2);
}

#[test]
fn blind_spots_of_the_task_read_rules_are_pinned() {
    // A key held in a constant or variable is not the literal.
    let keyed = in_test(r#"let a = node.properties[BUCKET]["status"]; let b = props[key];"#);
    assert_eq!(count(&scan_one("src/a.rs", &keyed), READ), 0);
    // `.get("task")` on a local alias of the properties is not seen.
    let alias = in_test(r#"let props = &node.properties; props.get("task");"#);
    assert_eq!(count(&scan_one("src/a.rs", &alias), READ), 0);
    // A path built at run time is not seen.
    let built = in_test(r#"run(&format!("json_extract(properties, '$.{}.status')", bucket));"#);
    assert_eq!(count(&scan_one("src/a.rs", &built), PATH), 0);
    // The scan resolves no types: an index by "task" on anything counts.
    let map = in_test(r#"let n = by_name["task"];"#);
    assert_eq!(count(&scan_one("src/a.rs", &map), READ), 1);
    // A macro whose arguments are not a comma-separated expression list (a
    // `proptest!` block) hides its body.
    let hidden = "#[cfg(test)] mod t { proptest! { #[test] fn f(x in 0..9) { let _ = out[\"properties\"].get(\"task\"); let _ = x[\"task\"]; } } }";
    assert_eq!(count(&scan_one("src/a.rs", hidden), READ), 0);
    // The builders crate's own sources are not test code, so a raw read there
    // (the accessor itself) is not counted.
    let accessor = r#"pub fn f(p: &Value) { let _ = p["task"]["status"]; }"#;
    assert_eq!(
        count(&scan_one("test-builders/src/task_props.rs", accessor), READ),
        0
    );
}
