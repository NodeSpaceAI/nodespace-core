// Covers the pure prerequisite-problem-list logic in
// scripts/build-windows-quick.ts against synthetic facts. The script's own
// top-level build (cargo xwin, tauri build) is behind `import.meta.main`, so
// importing it here runs nothing real -- no actual `which`/`brew`/`rustup`
// shelling, no cross-compile.
import { describe, expect, test } from "bun:test";
import { missingPrerequisites, TARGET, type PrereqFacts } from "./build-windows-quick";
import { missingPrerequisiteList } from "./windows-build-prereqs";

const ALL_PRESENT: PrereqFacts = {
  hasCargoXwin: true,
  hasLlvm: true,
  hasLldLink: true,
  hasNinja: true,
  hasMakensis: true,
  installedRustTargets: [TARGET],
};

describe("missingPrerequisiteList", () => {
  test("lists exactly the missing tools, each with an install command, in install order", () => {
    const missing = missingPrerequisiteList({
      ...ALL_PRESENT,
      hasNinja: false,
      installedRustTargets: ["aarch64-apple-darwin"],
    });
    expect(missing.map((p) => p.install?.join(" "))).toEqual([
      "brew install ninja",
      `rustup target add ${TARGET}`,
    ]);
  });

  test("lists nothing when every prerequisite is present", () => {
    expect(missingPrerequisiteList(ALL_PRESENT)).toEqual([]);
  });

  test("marks rustup itself as not installable by the setup command", () => {
    const [rustup] = missingPrerequisiteList({ ...ALL_PRESENT, installedRustTargets: null });
    expect(rustup.install).toBeNull();
  });
});

describe("missingPrerequisites", () => {
  test("reports nothing when every prerequisite is present", () => {
    expect(missingPrerequisites(ALL_PRESENT)).toEqual([]);
  });

  test("reports cargo-xwin missing with its install command", () => {
    const problems = missingPrerequisites({ ...ALL_PRESENT, hasCargoXwin: false });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toMatch(/cargo-xwin is not installed/);
    expect(problems[0]).toContain("cargo install --locked cargo-xwin");
  });

  test("reports llvm missing with its install command", () => {
    const problems = missingPrerequisites({ ...ALL_PRESENT, hasLlvm: false });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toMatch(/llvm \(clang-cl\) is not installed/);
    expect(problems[0]).toContain("brew install llvm");
  });

  // The regression this guards: Homebrew split lld-link out of the llvm
  // formula, so `brew install llvm` alone leaves cargo-xwin's linker step
  // broken -- this needs its own distinct check and install instruction, not
  // folded into the llvm one above.
  test("reports lld-link missing separately from llvm, with its own install command", () => {
    const problems = missingPrerequisites({ ...ALL_PRESENT, hasLldLink: false });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toMatch(/lld-link is not installed/);
    expect(problems[0]).toContain("brew install lld");
  });

  // The regression this guards: llama-cpp-sys-2's CMake build forces the
  // Ninja generator when cross-compiling, with no Unix Makefiles fallback --
  // discovered by running the real build without ninja installed.
  test("reports ninja missing with its install command", () => {
    const problems = missingPrerequisites({ ...ALL_PRESENT, hasNinja: false });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toMatch(/ninja is not installed/);
    expect(problems[0]).toContain("brew install ninja");
  });

  // The regression this guards: Tauri's NSIS bundler shells out to
  // `makensis` as its very last step -- discovered by running the real
  // build to completion (Rust compile succeeded fully) and having it fail
  // only there. Homebrew's formula is named `makensis`, not `nsis`.
  test("reports makensis missing with its install command", () => {
    const problems = missingPrerequisites({ ...ALL_PRESENT, hasMakensis: false });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toMatch(/makensis \(NSIS\) is not installed/);
    expect(problems[0]).toContain("brew install makensis");
  });

  test("reports rustup itself missing (installedRustTargets: null) distinctly from a missing target", () => {
    const problems = missingPrerequisites({ ...ALL_PRESENT, installedRustTargets: null });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toMatch(/rustup is not installed/);
    expect(problems[0]).not.toContain("rustup target add");
  });

  test("reports the target missing when rustup is present but the triple isn't installed", () => {
    const problems = missingPrerequisites({ ...ALL_PRESENT, installedRustTargets: ["aarch64-apple-darwin"] });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toContain(`rustup target add ${TARGET}`);
  });

  test("does not report the target missing when it's present alongside others", () => {
    const problems = missingPrerequisites({
      ...ALL_PRESENT,
      installedRustTargets: ["aarch64-apple-darwin", TARGET],
    });
    expect(problems).toEqual([]);
  });

  test("accumulates one problem per missing prerequisite, independently", () => {
    const problems = missingPrerequisites({
      hasCargoXwin: false,
      hasLlvm: false,
      hasLldLink: false,
      hasNinja: false,
      hasMakensis: false,
      installedRustTargets: null,
    });
    expect(problems).toHaveLength(6);
  });
});
