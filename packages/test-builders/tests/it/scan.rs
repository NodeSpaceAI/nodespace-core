//! The scan behind the literal ceiling: it reads the workspace's Rust sources
//! as syntax and counts, in test code, the full struct literals of the core
//! types and the raw SQL inserts into the `node` table.
//!
//! What it counts, exactly:
//!
//! - a struct expression whose path ends in a tracked type name and that has
//!   no `..base` (a literal with `..Default::default()` or `..other` survives
//!   a new field, so it is not a ripple);
//! - an occurrence of `INSERT [OR <verb>] INTO node` in a string literal;
//! - a raw read of a stored task's properties bucket, kind `TaskPropertyRead`:
//!   an index expression whose index is the string literal `"task"`
//!   (`x["task"]`, read or written), a `.get("task")` / `.get_mut("task")` call
//!   whose receiver is a field named `properties` or an index by the literal
//!   `"properties"` (`node.properties.get("task")`,
//!   `out["properties"].get("task")`), and a `.pointer("/task...")` /
//!   `.pointer_mut("/task...")` call whose literal path starts with `/task`;
//! - a SQL or JSON path to a task field, kind `TaskJsonPath`: each occurrence
//!   of `$.task` or `$."task"` that is followed by a path separator (`.`, `[`)
//!   or the end of the path (a quote, a space, a closing bracket, the end of
//!   the string) in a string literal, so `'$.task.status'` counts and
//!   `'$.task_queue'` does not. It is not tied to `json_extract`: the same
//!   stored name appears in `->`, `json_each` and EXPLAIN text, and any of them
//!   breaks when the bucket moves.
//!
//! A task read through `nodespace_test_builders::TaskProps`, or a path written
//! with `TaskProps::json_path`, contains neither literal, so it is not counted.
//!
//! "In test code" means: a file under `tests/`, `benches/`, `examples/` or a
//! `test-support` crate (its sources exist only for tests); a
//! file with an inner `#![cfg(test)]`; a file declared by a `#[cfg(test)] mod
//! name;` (directly or through another test file); and any `#[cfg(test)]` or
//! `#[test]` item inside a file.
//!
//! Blind spots, each pinned by a test in `scan_test.rs`:
//!
//! - A builder impl is exempt only where builders live: an `impl` of a type
//!   whose name ends in `Builder`, at `test-builders/src`, at
//!   `desktop-app/app-lib/test-support`, or at `core/src/ops/node_ops.rs`
//!   (paths under `packages`). The same impl
//!   anywhere else is counted, so a type named like a builder cannot hide a
//!   literal.
//! - It counts by type NAME (a path like `Enum::Node { .. }` is taken for an
//!   enum variant and skipped), not by resolved type: another struct called
//!   `Node` in a test counts, and a type renamed on import (`use ... as X`)
//!   does not.
//! - A literal built by a macro the scan cannot read as a comma-separated
//!   expression list (`macro_rules!` invocations with `=>` arms, `vec![x; n]`)
//!   is not seen. Common macros that take expressions (`assert_eq!`, `vec![a,
//!   b]`, `format!`) are read.
//! - SQL assembled from pieces at run time (`format!("INSERT INTO {t} ..")`)
//!   is not seen, and a statement in a `.sql` file is not read.
//! - A raw read is counted by the literal `"task"` where the index or the
//!   pointer is written: a key held in a variable or constant
//!   (`props[BUCKET]`), a bucket read through `.get(key)` on a local alias
//!   (`let props = &node.properties; props.get("task")`), and a path built at
//!   run time (`format!("$.{bucket}.status")`) are not seen. An index by the
//!   literal `"task"` on something that is not a node's properties (a map keyed
//!   by that word) is counted too, since the scan does not resolve types.
//! - Nothing reads a literal of the typed task properties (`json!({"task":
//!   ..})`): it is a JSON value, not a struct.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{Attribute, Expr, ExprStruct, Lit, Token};

/// The kinds the ceiling covers and the type names each one is counted by.
pub const KINDS: &[(&str, &[&str])] = &[
    ("Node", &["Node", "NodeEnvelope"]),
    ("CreateNodeRequest", &["CreateNodeRequest"]),
    ("CreateNodeInput", &["CreateNodeInput"]),
    ("SchemaField", &["SchemaField"]),
    ("SchemaNode", &["SchemaNode"]),
    ("TaskNode", &["TaskNode"]),
];

/// The kind for raw SQL inserts, counted by text rather than by type.
pub const RAW_INSERT_KIND: &str = "RawNodeInsert";

/// The kind for raw reads of a stored task's properties bucket.
pub const TASK_READ_KIND: &str = "TaskPropertyRead";

/// The kind for SQL or JSON paths to a task field.
pub const TASK_PATH_KIND: &str = "TaskJsonPath";

/// Every kind the ceiling file must name.
pub fn all_kinds() -> Vec<&'static str> {
    KINDS
        .iter()
        .map(|(k, _)| *k)
        .chain([RAW_INSERT_KIND, TASK_READ_KIND, TASK_PATH_KIND])
        .collect()
}

pub type Counts = BTreeMap<&'static str, u64>;

#[derive(Default)]
struct FileScan {
    /// Hits anywhere in the file.
    all: Counts,
    /// Hits inside `#[cfg(test)]` / `#[test]` items.
    in_test_items: Counts,
    /// `#[cfg(test)] mod x;` style declarations: (path candidates, in test).
    mod_decls: Vec<ModDecl>,
    whole_file_test: bool,
}

struct ModDecl {
    candidates: Vec<PathBuf>,
    in_test: bool,
}

fn is_test_attr(attr: &Attribute) -> bool {
    let path = attr.path();
    if path.is_ident("cfg") {
        let tokens = attr.meta.require_list().map(|l| l.tokens.to_string());
        return match tokens {
            Ok(t) => {
                let idents: Vec<&str> = t
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .collect();
                idents.contains(&"test") && !idents.contains(&"not")
            }
            Err(_) => false,
        };
    }
    // #[test], #[tokio::test], #[tokio::test(flavor = "multi_thread")]
    path.segments.last().is_some_and(|s| s.ident == "test")
}

fn any_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_test_attr)
}

/// Counts of `INSERT [OR verb] INTO node` in `text`, case-insensitive,
/// whitespace-insensitive, and not matching a longer table name.
pub fn raw_node_inserts_in(text: &str) -> u64 {
    let words: Vec<String> = text
        .to_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let mut hits = 0;
    for (i, w) in words.iter().enumerate() {
        if w != "insert" {
            continue;
        }
        let mut j = i + 1;
        if words.get(j).is_some_and(|w| w == "or") {
            j += 2;
        }
        if words.get(j).is_some_and(|w| w == "into") {
            if let Some(table) = words.get(j + 1) {
                let name: String = table
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if name == "node" {
                    hits += 1;
                }
            }
        }
    }
    hits
}

/// Occurrences of a JSON path into the `task` bucket in `text`: `$.task` or
/// `$."task"` followed by `.`, `[` or the end of the path.
pub fn task_paths_in(text: &str) -> u64 {
    let mut hits = 0;
    for needle in ["$.task", "$.\"task\""] {
        let mut rest = text;
        while let Some(at) = rest.find(needle) {
            rest = &rest[at + needle.len()..];
            let next = rest.chars().next();
            if !next.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-') {
                hits += 1;
            }
        }
    }
    hits
}

fn str_lit(e: &Expr) -> Option<String> {
    match e {
        Expr::Lit(l) => match &l.lit {
            Lit::Str(s) => Some(s.value()),
            _ => None,
        },
        Expr::Group(g) => str_lit(&g.expr),
        Expr::Paren(p) => str_lit(&p.expr),
        _ => None,
    }
}

/// A node's properties as the receiver of a call: a field named `properties`
/// or an index by the literal `"properties"`.
fn is_properties(e: &Expr) -> bool {
    match e {
        Expr::Field(f) => matches!(&f.member, syn::Member::Named(n) if n == "properties"),
        Expr::Index(i) => str_lit(&i.index).is_some_and(|k| k == "properties"),
        Expr::Paren(p) => is_properties(&p.expr),
        Expr::Reference(r) => is_properties(&r.expr),
        Expr::Group(g) => is_properties(&g.expr),
        _ => false,
    }
}

/// Whether `rel` (a path under the scanned `packages` directory) is a place
/// where builders live. Each home is an exact location, so a directory that
/// merely shares a name elsewhere does not qualify: the test-builders crate
/// sources, the app's test-support crate, and core's node ops file.
fn builder_home(rel: &Path) -> bool {
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    parts.starts_with(&["test-builders", "src"])
        || parts.starts_with(&["desktop-app", "app-lib", "test-support"])
        || parts == ["core", "src", "ops", "node_ops.rs"]
}

struct Scanner<'a> {
    file: &'a Path,
    builder_home: bool,
    in_test: bool,
    in_builder: bool,
    inline_mods: Vec<String>,
    out: FileScan,
}

impl Scanner<'_> {
    fn hit(&mut self, kind: &'static str, n: u64) {
        if self.in_builder {
            return;
        }
        *self.out.all.entry(kind).or_default() += n;
        if self.in_test {
            *self.out.in_test_items.entry(kind).or_default() += n;
        }
    }

    fn with_test<R>(&mut self, attrs: &[Attribute], f: impl FnOnce(&mut Self) -> R) -> R {
        let before = self.in_test;
        self.in_test = before || any_test_attr(attrs);
        let r = f(self);
        self.in_test = before;
        r
    }

    /// Where `mod name;` declared in this file may live.
    fn candidates(&self, name: &str, path_attr: Option<String>) -> Vec<PathBuf> {
        let dir = self.file.parent().unwrap_or_else(|| Path::new("."));
        if let Some(p) = path_attr {
            return vec![dir.join(p)];
        }
        let stem = self
            .file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let mut base = dir.to_path_buf();
        if !matches!(stem, "mod" | "lib" | "main") {
            base.push(stem);
        }
        for m in &self.inline_mods {
            base.push(m);
        }
        vec![
            base.join(format!("{name}.rs")),
            base.join(name).join("mod.rs"),
        ]
    }
}

impl<'ast> Visit<'ast> for Scanner<'_> {
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        let attrs = &i.attrs;
        let test_attr = any_test_attr(attrs);
        match &i.content {
            Some((_, items)) => {
                let before = self.in_test;
                self.in_test = before || test_attr;
                self.inline_mods.push(i.ident.to_string());
                for item in items {
                    self.visit_item(item);
                }
                self.inline_mods.pop();
                self.in_test = before;
            }
            None => {
                let path_attr = attrs.iter().find_map(|a| {
                    if !a.path().is_ident("path") {
                        return None;
                    }
                    match &a.meta {
                        syn::Meta::NameValue(nv) => match &nv.value {
                            Expr::Lit(l) => match &l.lit {
                                Lit::Str(s) => Some(s.value()),
                                _ => None,
                            },
                            _ => None,
                        },
                        _ => None,
                    }
                });
                let candidates = self.candidates(&i.ident.to_string(), path_attr);
                self.out.mod_decls.push(ModDecl {
                    candidates,
                    in_test: self.in_test || test_attr,
                });
            }
        }
    }

    // Doc comments and attribute arguments are text, not code.
    fn visit_attribute(&mut self, _: &'ast Attribute) {}

    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.with_test(&i.attrs, |s| syn::visit::visit_item_fn(s, i));
    }

    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        self.with_test(&i.attrs, |s| syn::visit::visit_impl_item_fn(s, i));
    }

    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        // The builders are where the one allowed literal lives: an impl of a
        // type named `*Builder`, in a place builders live, is not counted.
        let is_builder = self.builder_home
            && matches!(&*i.self_ty, syn::Type::Path(p)
            if p.path.segments.last().is_some_and(|s| s.ident.to_string().ends_with("Builder")));
        let before = self.in_builder;
        self.in_builder = before || is_builder;
        self.with_test(&i.attrs, |s| syn::visit::visit_item_impl(s, i));
        self.in_builder = before;
    }

    fn visit_item_const(&mut self, i: &'ast syn::ItemConst) {
        self.with_test(&i.attrs, |s| syn::visit::visit_item_const(s, i));
    }

    fn visit_item_static(&mut self, i: &'ast syn::ItemStatic) {
        self.with_test(&i.attrs, |s| syn::visit::visit_item_static(s, i));
    }

    fn visit_expr_struct(&mut self, e: &'ast ExprStruct) {
        // `Enum::Variant { .. }` is not the type: skip a path whose second to
        // last segment is a type (starts upper case), keep `module::Type`.
        let is_variant = e.path.segments.len() >= 2
            && e.path.segments[e.path.segments.len() - 2]
                .ident
                .to_string()
                .starts_with(|c: char| c.is_uppercase());
        if e.rest.is_none() && !is_variant {
            if let Some(last) = e.path.segments.last() {
                let name = last.ident.to_string();
                if let Some((kind, _)) = KINDS
                    .iter()
                    .find(|(_, names)| names.contains(&name.as_str()))
                {
                    self.hit(kind, 1);
                }
            }
        }
        syn::visit::visit_expr_struct(self, e);
    }

    fn visit_lit_str(&mut self, s: &'ast syn::LitStr) {
        let n = raw_node_inserts_in(&s.value());
        if n > 0 {
            self.hit(RAW_INSERT_KIND, n);
        }
        let n = task_paths_in(&s.value());
        if n > 0 {
            self.hit(TASK_PATH_KIND, n);
        }
    }

    fn visit_expr_index(&mut self, e: &'ast syn::ExprIndex) {
        if str_lit(&e.index).is_some_and(|k| k == "task") {
            self.hit(TASK_READ_KIND, 1);
        }
        syn::visit::visit_expr_index(self, e);
    }

    fn visit_expr_method_call(&mut self, e: &'ast syn::ExprMethodCall) {
        let method = e.method.to_string();
        let first = e.args.first().and_then(str_lit);
        let raw = match (method.as_str(), first) {
            ("get" | "get_mut", Some(key)) => key == "task" && is_properties(&e.receiver),
            ("pointer" | "pointer_mut", Some(path)) => {
                path == "/task" || path.starts_with("/task/")
            }
            _ => false,
        };
        if raw {
            self.hit(TASK_READ_KIND, 1);
        }
        syn::visit::visit_expr_method_call(self, e);
    }

    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        // Read the arguments as comma-separated expressions; a macro whose
        // arguments are not (macro_rules arms, `vec![x; n]`) is not seen.
        use syn::parse::Parser;
        let parser = Punctuated::<Expr, Token![,]>::parse_terminated;
        if let Ok(args) = parser.parse2(m.tokens.clone()) {
            for arg in &args {
                self.visit_expr(arg);
            }
        }
    }
}

fn scan_source(path: &Path, rel: &Path, source: &str) -> Result<FileScan, syn::Error> {
    let file = syn::parse_file(source)?;
    let mut scanner = Scanner {
        file: path,
        builder_home: builder_home(rel),
        in_test: false,
        in_builder: false,
        inline_mods: Vec::new(),
        out: FileScan::default(),
    };
    scanner.out.whole_file_test = any_test_attr_inner(&file.attrs);
    scanner.visit_file(&file);
    Ok(scanner.out)
}

fn any_test_attr_inner(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| matches!(a.style, syn::AttrStyle::Inner(_)) && is_test_attr(a))
}

fn rust_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if name == "target" || name == "node_modules" || name.starts_with('.') {
                continue;
            }
            rust_files(&path, out);
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// The result of a scan.
pub struct ScanResult {
    pub totals: Counts,
    /// Per file, the kinds it holds (for the failure message).
    pub per_file: BTreeMap<PathBuf, Counts>,
    /// Files that did not parse; the scan fails on any, since an unread file
    /// would be a silent hole in the count.
    pub unparsed: Vec<(PathBuf, String)>,
}

/// Scans every `.rs` file under `root` except those under a path in `exclude`.
pub fn scan_tree(root: &Path, exclude: &[PathBuf]) -> ScanResult {
    let mut files = Vec::new();
    rust_files(root, &mut files);
    files.retain(|f| !exclude.iter().any(|e| f.starts_with(e)));
    files.sort();
    let mut scans: BTreeMap<PathBuf, FileScan> = BTreeMap::new();
    let mut unparsed = Vec::new();
    for f in &files {
        let source = fs::read_to_string(f).unwrap_or_default();
        match scan_source(f, f.strip_prefix(root).unwrap_or(f), &source) {
            Ok(s) => {
                scans.insert(f.clone(), s);
            }
            Err(e) => unparsed.push((f.clone(), e.to_string())),
        }
    }

    // Files that are wholly test code.
    let mut test_files: BTreeSet<PathBuf> = BTreeSet::new();
    for (path, scan) in &scans {
        let rel = path.strip_prefix(root).unwrap_or(path);
        let in_test_dir = rel.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some("tests") | Some("benches") | Some("examples") | Some("test-support")
            )
        });
        if in_test_dir || scan.whole_file_test {
            test_files.insert(path.clone());
        }
    }
    loop {
        let mut grew = false;
        for (path, scan) in &scans {
            for decl in &scan.mod_decls {
                if !(decl.in_test || test_files.contains(path)) {
                    continue;
                }
                for c in &decl.candidates {
                    if scans.contains_key(c) && test_files.insert(c.clone()) {
                        grew = true;
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }

    let mut totals = Counts::new();
    let mut per_file = BTreeMap::new();
    for (path, scan) in &scans {
        let counts = if test_files.contains(path) {
            &scan.all
        } else {
            &scan.in_test_items
        };
        if counts.is_empty() {
            continue;
        }
        for (k, n) in counts {
            *totals.entry(*k).or_default() += n;
        }
        per_file.insert(path.clone(), counts.clone());
    }
    ScanResult {
        totals,
        per_file,
        unparsed,
    }
}
