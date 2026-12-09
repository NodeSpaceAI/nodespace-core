//! Lists the seeded skill files for `src/skill_pipeline.rs`, which builds each
//! one in with `include_str!`. A skill is added or removed by adding or
//! removing its file under `src/seeds/skills/`, with no change to Rust code.

use std::path::PathBuf;
use std::{env, fs};

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
        .join("src")
        .join("seeds")
        .join("skills");
    println!("cargo:rerun-if-changed=build.rs");
    // A directory is scanned whole: adding, removing or editing a file there
    // runs this again.
    println!("cargo:rerun-if-changed={}", dir.display());

    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
                .file_name()
                .into_string()
                .unwrap_or_else(|name| panic!("{name:?} in {} is not UTF-8", dir.display()))
        })
        .filter(|name| name.ends_with(".md"))
        .collect();
    names.sort();

    let mut out = String::from(
        "/// Every seeded skill file, by file name, with its text, in file name order.\n\
         const SKILL_FILES: &[(&str, &str)] = &[\n",
    );
    for name in &names {
        out.push_str(&format!(
            "    ({name:?}, include_str!({:?})),\n",
            dir.join(name).display().to_string()
        ));
    }
    out.push_str("];\n");

    let target =
        PathBuf::from(env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("skill_files.rs");
    fs::write(&target, out).unwrap_or_else(|e| panic!("write {}: {e}", target.display()));
}
