// Covers the freshness/idempotency helpers in scripts/build-skill.ts against
// synthetic trees. The script's own top-level build is behind
// `import.meta.main`, so importing it here runs nothing -- these exercise the
// pure filesystem logic only, no `tsc` and no 58MB `bun build --compile`.
//
// What the helpers exist to protect: everything build-skill.ts stages is a
// `cargo:rerun-if-changed` input of nodespace-app's build script, so a
// rewritten byte (or merely a fresher mtime on identical content) forces a
// full crate rebuild on every `dev:tauri`. See the script's module doc.
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
  bunCompileTarget,
  compileInputs,
  compileInstaller,
  describeSkillExtensions,
  isNotACompileInput,
  isOutputFresh,
  listFilesRecursive,
  newestMtimeMs,
  parseTargetArg,
  pruneEmptyDirs,
  readSkillExtensions,
  SKILL_EXTENSIONS_VAR,
  STAGED_ENTRIES,
  stagedSources,
  stageSkillResources,
  syncFilesByContent,
  treeSources,
  type SkillExtensions,
} from "./build-skill";
import {
  cliSatisfies,
  MIN_CLI_VERSION_PLACEHOLDER,
  stampMinCliVersion,
  workspaceVersion,
} from "../packages/skill/src/min-cli-version";
import {
  buildSkillMd,
  computeSkillDigest,
  readSkillDigest,
} from "../packages/skill/src/skill-digest";

let root: string;

beforeEach(() => {
  root = mkdtempSync(join(tmpdir(), "build-skill-test-"));
});

afterEach(() => {
  rmSync(root, { recursive: true, force: true });
});

/** Writes `content` to `root/rel`, creating parent directories as needed. */
function write(rel: string, content: string): string {
  const abs = join(root, rel);
  mkdirSync(dirname(abs), { recursive: true });
  writeFileSync(abs, content);
  return abs;
}

/** Stamps an absolute path's mtime to a fixed epoch-seconds value. */
function setMtime(abs: string, seconds: number): void {
  utimesSync(abs, seconds, seconds);
}

describe("listFilesRecursive", () => {
  test("returns every nested file relative to the root", () => {
    write("tree/a.txt", "a");
    write("tree/nested/b.txt", "b");
    write("tree/nested/deeper/c.txt", "c");

    expect(listFilesRecursive(join(root, "tree")).sort()).toEqual([
      "a.txt",
      join("nested", "b.txt"),
      join("nested", "deeper", "c.txt"),
    ].sort());
  });

  test("returns nothing for a path that does not exist", () => {
    expect(listFilesRecursive(join(root, "absent"))).toEqual([]);
  });

  test("returns the single empty relative path for a plain file", () => {
    // Lets a plain file (SKILL.md, package.json) feed the same sync loop as a
    // directory tree without a separate branch at the call site.
    write("SKILL.md", "# skill");
    expect(listFilesRecursive(join(root, "SKILL.md"))).toEqual([""]);
  });
});

describe("newestMtimeMs", () => {
  test("returns the newest mtime across mixed files and trees", () => {
    const older = write("tree/old.txt", "old");
    const newer = write("tree/nested/new.txt", "new");
    const loose = write("loose.txt", "loose");
    setMtime(older, 1_000);
    setMtime(newer, 3_000);
    setMtime(loose, 2_000);

    expect(newestMtimeMs([join(root, "tree"), join(root, "loose.txt")])).toBe(3_000_000);
  });

  test("returns null when none of the paths exist", () => {
    expect(newestMtimeMs([join(root, "absent"), join(root, "also-absent")])).toBeNull();
  });

  test("skips missing paths rather than erroring", () => {
    const present = write("present.txt", "here");
    setMtime(present, 1_500);

    expect(newestMtimeMs([join(root, "absent"), join(root, "present.txt")])).toBe(1_500_000);
  });
});

describe("isOutputFresh", () => {
  test("is false when the output does not exist", () => {
    write("src/install.ts", "export {};");
    expect(isOutputFresh(join(root, "out.bin"), [join(root, "src")])).toBe(false);
  });

  test("is true when the output is newer than every input", () => {
    const input = write("src/install.ts", "export {};");
    const output = write("out.bin", "compiled");
    setMtime(input, 1_000);
    setMtime(output, 2_000);

    expect(isOutputFresh(output, [join(root, "src")])).toBe(true);
  });

  test("is true when the output ties the newest input exactly", () => {
    // Coarse filesystem timestamps can make a legitimately-fresh output land
    // on the same tick as its input; treating a tie as stale would recompile
    // 58MB on every run on such a filesystem.
    const input = write("src/install.ts", "export {};");
    const output = write("out.bin", "compiled");
    setMtime(input, 1_000);
    setMtime(output, 1_000);

    expect(isOutputFresh(output, [join(root, "src")])).toBe(true);
  });

  test("is false when any single nested input is newer than the output", () => {
    const untouched = write("src/install.ts", "export {};");
    const edited = write("src/nested/agents.ts", "export const AGENTS = {};");
    const output = write("out.bin", "compiled");
    setMtime(untouched, 1_000);
    setMtime(output, 2_000);
    setMtime(edited, 3_000);

    expect(isOutputFresh(output, [join(root, "src")])).toBe(false);
  });

  test("is true when the output exists but no input does", () => {
    const output = write("out.bin", "compiled");
    setMtime(output, 1_000);

    expect(isOutputFresh(output, [join(root, "absent")])).toBe(true);
  });

  test("stays fresh when the only newer input is one the ignore predicate drops", () => {
    const source = write("src/install.ts", "export {};");
    const skillTest = write("src/tests/install.test.ts", "test();");
    const output = write("out.bin", "compiled");
    setMtime(source, 1_000);
    setMtime(output, 2_000);
    setMtime(skillTest, 3_000);

    expect(isOutputFresh(output, [join(root, "src")])).toBe(false);
    expect(isOutputFresh(output, [join(root, "src")], isNotACompileInput)).toBe(true);
  });
});

describe("isNotACompileInput", () => {
  test("drops src/tests, which install.ts never reaches", () => {
    expect(isNotACompileInput("tests")).toBe(true);
    expect(isNotACompileInput(join("tests", "install.test.ts"))).toBe(true);
    expect(isNotACompileInput(join("tests", "nested", "deep.test.ts"))).toBe(true);
  });

  test("keeps the sources that are bundled", () => {
    expect(isNotACompileInput("install.ts")).toBe(false);
    expect(isNotACompileInput("installer.ts")).toBe(false);
    expect(isNotACompileInput("agents.ts")).toBe(false);
  });

  test("does not drop a non-test path that merely starts with the word", () => {
    expect(isNotACompileInput("tests-helper.ts")).toBe(false);
  });
});

/** Mirrors every file under `srcRoot` onto `destRoot`: how an entry with no additions is staged. */
function syncTree(srcRoot: string, destRoot: string): number {
  return syncFilesByContent(treeSources(srcRoot), destRoot);
}

describe("syncFilesByContent mirroring a source tree", () => {
  test("copies a tree that has never been staged", () => {
    write("src/a.txt", "a");
    write("src/nested/b.txt", "b");

    const changed = syncTree(join(root, "src"), join(root, "dest"));

    expect(changed).toBe(2);
    expect(readFileSync(join(root, "dest", "a.txt"), "utf8")).toBe("a");
    expect(readFileSync(join(root, "dest", "nested", "b.txt"), "utf8")).toBe("b");
  });

  test("rewrites nothing and preserves mtimes when content is identical", () => {
    // The central guarantee: `tsc` rewrites dist/*.js every run with
    // byte-identical output, so a mtime-based staging check would churn. A
    // preserved dest mtime is what keeps nodespace-app's build script valid.
    write("src/a.txt", "a");
    write("src/nested/b.txt", "b");
    syncTree(join(root, "src"), join(root, "dest"));

    const before = listFilesRecursive(join(root, "dest")).map((rel) =>
      statSync(join(root, "dest", rel)).mtimeMs,
    );
    // Re-stamp the sources newer, as a fresh `tsc` run would.
    setMtime(join(root, "src", "a.txt"), 9_000);
    setMtime(join(root, "src", "nested", "b.txt"), 9_000);

    const changed = syncTree(join(root, "src"), join(root, "dest"));

    expect(changed).toBe(0);
    const after = listFilesRecursive(join(root, "dest")).map((rel) =>
      statSync(join(root, "dest", rel)).mtimeMs,
    );
    expect(after).toEqual(before);
  });

  test("rewrites only the file whose content actually changed", () => {
    write("src/a.txt", "a");
    write("src/b.txt", "b");
    syncTree(join(root, "src"), join(root, "dest"));
    const untouchedBefore = statSync(join(root, "dest", "b.txt")).mtimeMs;

    write("src/a.txt", "a-edited");
    const changed = syncTree(join(root, "src"), join(root, "dest"));

    expect(changed).toBe(1);
    expect(readFileSync(join(root, "dest", "a.txt"), "utf8")).toBe("a-edited");
    expect(statSync(join(root, "dest", "b.txt")).mtimeMs).toBe(untouchedBefore);
  });

  test("deletes a staged file that no longer exists in the source", () => {
    write("src/keep.txt", "keep");
    write("src/gone.txt", "gone");
    syncTree(join(root, "src"), join(root, "dest"));

    rmSync(join(root, "src", "gone.txt"));
    const changed = syncTree(join(root, "src"), join(root, "dest"));

    expect(changed).toBe(1);
    expect(existsSync(join(root, "dest", "gone.txt"))).toBe(false);
    expect(existsSync(join(root, "dest", "keep.txt"))).toBe(true);
  });

  test("self-heals when a staged directory is now a plain file in the source", () => {
    // Byte-comparing a directory throws EISDIR. Clearing the flipped path and
    // rebuilding it keeps the staging self-correcting rather than wedging on
    // an error whose remedy isn't obvious from the message.
    mkdirSync(join(root, "dest", "SKILL.md"), { recursive: true });
    writeFileSync(join(root, "dest", "SKILL.md", "stray.txt"), "stale");
    write("SKILL.md", "# skill");

    const changed = syncTree(join(root, "SKILL.md"), join(root, "dest", "SKILL.md"));

    expect(changed).toBe(1);
    expect(statSync(join(root, "dest", "SKILL.md")).isFile()).toBe(true);
    expect(readFileSync(join(root, "dest", "SKILL.md"), "utf8")).toBe("# skill");
  });

  test("self-heals when a staged file is now a directory in the source", () => {
    write("dest/refs", "was a file");
    write("refs/cli.md", "# cli");

    const changed = syncTree(join(root, "refs"), join(root, "dest", "refs"));

    expect(changed).toBe(1);
    expect(readFileSync(join(root, "dest", "refs", "cli.md"), "utf8")).toBe("# cli");
  });

  test("self-heals a nested path that flipped from directory to file", () => {
    write("src/nested/a.txt", "a");
    syncTree(join(root, "src"), join(root, "dest"));
    rmSync(join(root, "src", "nested"), { recursive: true });
    write("src/nested", "now a file");

    const changed = syncTree(join(root, "src"), join(root, "dest"));

    expect(changed).toBeGreaterThan(0);
    expect(readFileSync(join(root, "dest", "nested"), "utf8")).toBe("now a file");
  });

  test("stages a plain file as a plain file", () => {
    write("SKILL.md", "# skill");

    const changed = syncTree(join(root, "SKILL.md"), join(root, "dest", "SKILL.md"));

    expect(changed).toBe(1);
    expect(readFileSync(join(root, "dest", "SKILL.md"), "utf8")).toBe("# skill");
    expect(syncTree(join(root, "SKILL.md"), join(root, "dest", "SKILL.md"))).toBe(0);
  });
});

describe("pruneEmptyDirs", () => {
  test("removes emptied nested directories but keeps the root", () => {
    mkdirSync(join(root, "stage", "empty", "deeper"), { recursive: true });
    write("stage/kept/file.txt", "x");

    pruneEmptyDirs(join(root, "stage"));

    expect(existsSync(join(root, "stage"))).toBe(true);
    expect(existsSync(join(root, "stage", "empty"))).toBe(false);
    expect(existsSync(join(root, "stage", "kept", "file.txt"))).toBe(true);
  });

  test("keeps a root that is itself empty", () => {
    mkdirSync(join(root, "stage"), { recursive: true });

    pruneEmptyDirs(join(root, "stage"));

    expect(existsSync(join(root, "stage"))).toBe(true);
  });
});

describe("compileInputs", () => {
  test("covers the sources bun build --compile actually bundles", () => {
    expect(compileInputs("/skill")).toEqual([
      join("/skill", "src"),
      join("/skill", "package.json"),
      join("/skill", "tsconfig.json"),
    ]);
  });

  test("the ignored subtree is the one packages/skill's tsconfig excludes", () => {
    // Guards against drift: if that tsconfig ever stops excluding src/tests,
    // the ignore predicate here would be silently skipping a real input.
    const tsconfig = readFileSync(
      join(import.meta.dir, "..", "packages", "skill", "tsconfig.json"),
      "utf8",
    );
    expect(tsconfig).toContain("src/tests/**/*");
    expect(isNotACompileInput(join("tests", "install.test.ts"))).toBe(true);
  });

  test("excludes the runtime-only resources read via --resource-root", () => {
    // SKILL.md/references/plugins are read at runtime from the staged resource
    // root, never bundled. Counting them would recompile 58MB whenever a doc
    // line moved -- exactly the tax the guard exists to remove.
    const inputs = compileInputs("/skill");
    for (const runtimeOnly of ["SKILL.md", "references", "plugins", "dist"]) {
      expect(inputs).not.toContain(join("/skill", runtimeOnly));
    }
  });
});

describe("bunCompileTarget", () => {
  test("maps the Windows cross-compile triple to Bun's target string", () => {
    expect(bunCompileTarget("x86_64-pc-windows-msvc")).toBe("bun-windows-x64");
  });

  test("maps both macOS host triples", () => {
    expect(bunCompileTarget("aarch64-apple-darwin")).toBe("bun-darwin-arm64");
    expect(bunCompileTarget("x86_64-apple-darwin")).toBe("bun-darwin-x64");
  });

  test("maps both Linux triples, so the ARM leg never builds a host binary", () => {
    expect(bunCompileTarget("aarch64-unknown-linux-gnu")).toBe("bun-linux-arm64");
    expect(bunCompileTarget("x86_64-unknown-linux-gnu")).toBe("bun-linux-x64");
  });

  test("release.yml headless matrix bun_target agrees with bunCompileTarget", () => {
    const workflow = readFileSync(
      join(import.meta.dir, "..", ".github", "workflows", "release.yml"),
      "utf8",
    );
    const start = workflow.indexOf("  build-headless:");
    const matrix = workflow.slice(start, workflow.indexOf("runs-on:", start));
    const legs = [...matrix.matchAll(/target: (\S+)\n\s+bun_target: (\S+)\n/g)];
    expect(legs.length).toBe(4);
    for (const [, triple, bunTarget] of legs) {
      expect(bunTarget).toBe(bunCompileTarget(triple));
    }
    expect(workflow).toContain('--target="${{ matrix.bun_target }}"');
  });

  test("throws on a triple with no known Bun target", () => {
    expect(() => bunCompileTarget("riscv64-unknown-linux-gnu")).toThrow(
      /no Bun cross-compile target known/,
    );
  });
});

describe("parseTargetArg", () => {
  test("returns undefined when --target is absent", () => {
    expect(parseTargetArg(["bun", "build-skill.ts"])).toBeUndefined();
  });

  test("returns the triple following --target", () => {
    expect(parseTargetArg(["bun", "build-skill.ts", "--target", "x86_64-pc-windows-msvc"])).toBe(
      "x86_64-pc-windows-msvc",
    );
  });

  test("throws when --target has no value after it", () => {
    expect(() => parseTargetArg(["bun", "build-skill.ts", "--target"])).toThrow(
      /--target requires a Rust target triple/,
    );
  });
});

describe("compileInstaller", () => {
  test("produces a runnable binary at outfile and leaves no temp file behind", async () => {
    const entrypoint = write("entry.ts", "console.log('hello from installer');");
    const outfile = join(root, "installer");

    await compileInstaller(entrypoint, outfile);

    expect(existsSync(outfile)).toBe(true);
    expect(statSync(outfile).size).toBeGreaterThan(0);
    expect(listFilesRecursive(root).filter((rel) => rel.includes(".tmp-"))).toEqual([]);
  }, 60_000);

  test("never names outfile as the compile target", async () => {
    // The load-bearing property. A real `bun build --compile` resolves and
    // bundles before opening its output, so no malformed entrypoint can
    // reproduce a partial write from outside -- which is exactly why this
    // asserts the seam instead: outfile must only ever be written by the
    // rename, never handed to the compiler.
    const outfile = join(root, "installer");
    const targets: string[] = [];

    await compileInstaller("entry.ts", outfile, async (_entry, target) => {
      targets.push(target);
      writeFileSync(target, "compiled bytes");
    });

    expect(targets).toHaveLength(1);
    expect(targets[0]).not.toBe(outfile);
    expect(readFileSync(outfile, "utf8")).toBe("compiled bytes");
  });

  test("a compile that dies mid-write leaves the previous binary untouched", async () => {
    // The latch this guards against: a compile killed partway through writing
    // 58MB must not leave a freshly-stamped truncated outfile, or
    // isOutputFresh reports it fresh forever and every later run silently
    // ships the corrupt binary. Reverting compileInstaller to write outfile
    // directly fails this test.
    const outfile = write("installer", "previous good binary");
    setMtime(outfile, 1_000);

    await expect(
      compileInstaller("entry.ts", outfile, async (_entry, target) => {
        writeFileSync(target, "truncated par");
        throw new Error("killed mid-write");
      }),
    ).rejects.toThrow("killed mid-write");

    expect(readFileSync(outfile, "utf8")).toBe("previous good binary");
    expect(statSync(outfile).mtimeMs).toBe(1_000_000);
    expect(listFilesRecursive(root).filter((rel) => rel.includes(".tmp-"))).toEqual([]);
  });

  test("a compile that dies mid-write leaves the output still stale, so the next run retries", async () => {
    // The end-to-end consequence: after a failure the guard must still say
    // "not fresh" rather than latching on the partial artifact.
    const source = write("src/entry.ts", "console.log('x');");
    const outfile = write("installer", "previous good binary");
    setMtime(outfile, 1_000);
    setMtime(source, 5_000);

    await expect(
      compileInstaller("entry.ts", outfile, async (_entry, target) => {
        writeFileSync(target, "truncated par");
        throw new Error("killed mid-write");
      }),
    ).rejects.toThrow();

    expect(isOutputFresh(outfile, [join(root, "src")])).toBe(false);
  });

  test("sweeps a temp file orphaned by an earlier hard kill", async () => {
    // A SIGKILL skips the catch, so nothing would otherwise reclaim a ~58MB
    // partial. Sweeping on the next call bounds it at one per interrupted run.
    const outfile = join(root, "installer");
    writeFileSync(`${outfile}.tmp-999999`, "orphaned 58MB partial");

    await compileInstaller("entry.ts", outfile, async (_entry, target) => {
      writeFileSync(target, "compiled bytes");
    });

    expect(listFilesRecursive(root).filter((rel) => rel.includes(".tmp-"))).toEqual([]);
    expect(readFileSync(outfile, "utf8")).toBe("compiled bytes");
  });

  test("does not sweep unrelated files in the output directory", async () => {
    const outfile = join(root, "installer");
    writeFileSync(join(root, "nodespaced"), "a different sidecar");
    writeFileSync(join(root, "installer-other.tmp-1"), "another binary's temp");

    await compileInstaller("entry.ts", outfile, async (_entry, target) => {
      writeFileSync(target, "compiled bytes");
    });

    expect(readFileSync(join(root, "nodespaced"), "utf8")).toBe("a different sidecar");
    expect(readFileSync(join(root, "installer-other.tmp-1"), "utf8")).toBe(
      "another binary's temp",
    );
  });

  test("keeps outfile's extension on the compile target", async () => {
    // The regression this guards: `bun build --compile` on Windows silently
    // appends `.exe` to a target that doesn't already end in it, so a naive
    // `${outfile}.tmp-${pid}` target (extension-less) gets written to a
    // different path than the one compileInstaller then tries to rename,
    // and the rename 404s. The tmp marker must land before the extension,
    // not after, on every platform outfile might carry one on.
    const outfile = join(root, "installer.exe");
    const targets: string[] = [];

    await compileInstaller("entry.ts", outfile, async (_entry, target) => {
      targets.push(target);
      writeFileSync(target, "compiled bytes");
    });

    expect(targets[0]).toMatch(/\.exe$/);
    expect(readFileSync(outfile, "utf8")).toBe("compiled bytes");
  });

  test("sweeps an orphaned temp file for an outfile that carries an extension", async () => {
    const outfile = join(root, "installer.exe");
    writeFileSync(join(root, "installer.tmp-999999.exe"), "orphaned 58MB partial");

    await compileInstaller("entry.ts", outfile, async (_entry, target) => {
      writeFileSync(target, "compiled bytes");
    });

    expect(listFilesRecursive(root).filter((rel) => rel.includes(".tmp-"))).toEqual([]);
    expect(readFileSync(outfile, "utf8")).toBe("compiled bytes");
  });

  test("rejects with the compiler's own error, unwrapped", async () => {
    const outfile = join(root, "installer");
    const failure = new Error("bun build exited with code 1");

    await expect(
      compileInstaller("entry.ts", outfile, () => Promise.reject(failure)),
    ).rejects.toBe(failure);

    expect(existsSync(outfile)).toBe(false);
  });
});

const FIXTURE_DIR = join(import.meta.dir, "fixtures", "skill-extension");
const CORE_REFERENCES_DIR = join(import.meta.dir, "..", "packages", "skill", "references");

/** Reads the extension at `dir`, which must exist, against a core `references/` holding `coreReferences`. */
function readExtension(dir: string, coreReferences: string[] = ["cli.md"]): SkillExtensions {
  for (const name of coreReferences) write(`core-references/${name}`, `# core ${name}`);
  const extensions = readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: dir }, join(root, "core-references"));
  if (!extensions) throw new Error("expected an extension");
  return extensions;
}

describe("syncFilesByContent", () => {
  test("writes a bytes source, then leaves it alone while its bytes are unchanged", () => {
    const files = new Map([["a.txt", { bytes: Buffer.from("a") }]]);
    expect(syncFilesByContent(files, join(root, "dest"))).toBe(1);
    expect(readFileSync(join(root, "dest", "a.txt"), "utf8")).toBe("a");
    setMtime(join(root, "dest", "a.txt"), 1_000);

    expect(syncFilesByContent(files, join(root, "dest"))).toBe(0);
    expect(statSync(join(root, "dest", "a.txt")).mtimeMs).toBe(1_000_000);

    expect(syncFilesByContent(new Map([["a.txt", { bytes: Buffer.from("b") }]]), join(root, "dest"))).toBe(1);
    expect(readFileSync(join(root, "dest", "a.txt"), "utf8")).toBe("b");
  });

  test("removes a staged plain file when the map is empty", () => {
    write("dest", "was a file");

    expect(syncFilesByContent(new Map(), join(root, "dest"))).toBe(1);
    expect(existsSync(join(root, "dest"))).toBe(false);
  });

  test("removes a file the map no longer holds", () => {
    write("dest/old.txt", "old");
    const files = new Map([["new.txt", { bytes: Buffer.from("new") }]]);

    expect(syncFilesByContent(files, join(root, "dest"))).toBe(2);

    expect(existsSync(join(root, "dest", "old.txt"))).toBe(false);
    expect(existsSync(join(root, "dest", "new.txt"))).toBe(true);
  });
});

describe("readSkillExtensions", () => {
  test("returns undefined when the variable is unset", () => {
    expect(readSkillExtensions({})).toBeUndefined();
  });

  test("returns undefined when the variable is empty", () => {
    expect(readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: "" })).toBeUndefined();
  });

  test("returns the added reference and the fragment of the fixture directory", () => {
    const extensions = readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: FIXTURE_DIR });

    expect(extensions).toEqual({
      dir: FIXTURE_DIR,
      references: new Map([["fixture-guide.md", join(FIXTURE_DIR, "references", "fixture-guide.md")]]),
      fragment: readFileSync(join(FIXTURE_DIR, "SKILL.md"), "utf8"),
    });
    expect(extensions?.fragment).toContain("references/fixture-guide.md");
  });

  test("resolves a relative path against the directory the build runs from", () => {
    write("ext/references/extra.md", "# extra");
    const cwd = process.cwd();
    process.chdir(root);
    try {
      const extensions = readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: "ext" }, join(root, "none"));

      expect(extensions?.dir).toBe(realpathSync(join(root, "ext")));
      expect([...(extensions?.references.values() ?? [])]).toEqual([
        join(realpathSync(root), "ext", "references", "extra.md"),
      ]);
    } finally {
      process.chdir(cwd);
    }
  });

  test("accepts a directory with only references, only a fragment, or nothing", () => {
    write("refs-only/references/a.md", "# a");
    write("fragment-only/SKILL.md", "fragment\n");
    mkdirSync(join(root, "empty"));

    expect([...readExtension(join(root, "refs-only")).references.keys()]).toEqual(["a.md"]);
    expect(readExtension(join(root, "refs-only")).fragment).toBeUndefined();
    expect(readExtension(join(root, "fragment-only")).references.size).toBe(0);
    expect(readExtension(join(root, "fragment-only")).fragment).toBe("fragment\n");
    expect(readExtension(join(root, "empty"))).toEqual({ dir: join(root, "empty"), references: new Map() });
  });

  test("skips dot-entries at the root and under references/", () => {
    write("ext/.DS_Store", "x");
    write("ext/.git/HEAD", "ref: refs/heads/main\n");
    write("ext/references/.DS_Store", "x");
    write("ext/references/.gitkeep", "");
    write("ext/references/.notes.md", "# hidden");
    write("ext/references/a.md", "# a");

    const extensions = readExtension(join(root, "ext"));

    expect([...extensions.references.keys()]).toEqual(["a.md"]);
    expect(extensions.fragment).toBeUndefined();
  });

  test("lists references in name order, whatever order the directory lists them in", () => {
    for (const name of ["b.md", "c.md", "a.md"]) write(`ext/references/${name}`, `# ${name}`);

    expect([...readExtension(join(root, "ext")).references.keys()]).toEqual(["a.md", "b.md", "c.md"]);
  });

  describe("rejects", () => {
    // Each case lays out `ext` and names the problem the error must report.
    // Core's own references hold `cli.md` (each test writes it after `arrange`).
    const cases: [name: string, arrange: (ext: string) => void, problem: string][] = [
      ["a directory that does not exist", () => undefined, "the directory does not exist"],
      ["a path that is a file", (ext) => writeFileSync(ext, "x"), "it is not a directory"],
      [
        "a stray file at the root",
        () => write(`ext/notes.txt`, "x"),
        "unexpected entry 'notes.txt'; only SKILL.md and references/*.md are accepted",
      ],
      [
        "a stray directory at the root",
        (ext) => mkdirSync(join(ext, "extra"), { recursive: true }),
        "unexpected entry 'extra'",
      ],
      [
        "a subdirectory under references/",
        () => write(`ext/references/nested/deep.md`, "x"),
        "references/nested is a directory; references must be flat",
      ],
      [
        "a non-.md file under references/",
        () => write(`ext/references/data.json`, "{}"),
        "references/data.json is not a .md file",
      ],
      [
        "a references entry that is not a regular file",
        (ext) => {
          mkdirSync(join(ext, "references"), { recursive: true });
          symlinkSync(join(root, "elsewhere.md"), join(ext, "references", "link.md"));
        },
        "references/link.md is not a regular file",
      ],
      ["a references that is a file", () => write(`ext/references`, "x"), "references is not a directory"],
      [
        "a references that is a symlink",
        (ext) => {
          mkdirSync(join(root, "real-references"), { recursive: true });
          mkdirSync(ext, { recursive: true });
          symlinkSync(join(root, "real-references"), join(ext, "references"));
        },
        "references is a symlink; symlinks are not accepted",
      ],
      [
        "a SKILL.md that is a directory",
        (ext) => mkdirSync(join(ext, "SKILL.md"), { recursive: true }),
        "SKILL.md is not a regular file",
      ],
      ["an empty SKILL.md", () => write(`ext/SKILL.md`, "  \n"), "SKILL.md is empty"],
      [
        "a reference named like one of core's",
        () => write(`ext/references/cli.md`, "x"),
        "references/cli.md has the same name as one of core's references",
      ],
      [
        "a reference named like one of core's apart from case",
        () => write(`ext/references/CLI.md`, "x"),
        "references/CLI.md has the same name as one of core's references",
      ],
    ];

    for (const [name, arrange, problem] of cases) {
      test(name, () => {
        const ext = join(root, "ext");
        arrange(ext);
        write("core-references/cli.md", "# core cli");

        expect(() =>
          readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: ext }, join(root, "core-references")),
        ).toThrow(`${SKILL_EXTENSIONS_VAR} (${ext}): ${problem}`);
      });
    }

    test("a reference named like one of core's apart from case, whichever way round", () => {
      write("core-references/Guide.md", "# core guide");
      write("ext/references/guide.md", "x");

      expect(() =>
        readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: join(root, "ext") }, join(root, "core-references")),
      ).toThrow("references/guide.md has the same name as one of core's references");
    });

    test("a reference named like one of the real core references", () => {
      const [coreReference] = readdirSync(CORE_REFERENCES_DIR);
      write(`ext/references/${coreReference}`, "x");

      expect(() => readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: join(root, "ext") })).toThrow(
        `references/${coreReference} has the same name as one of core's references`,
      );
    });
  });
});

describe("describeSkillExtensions", () => {
  test("names the directory, each added reference and the fragment", () => {
    const line = describeSkillExtensions({
      dir: "/ext",
      references: new Map([
        ["a.md", "/ext/references/a.md"],
        ["b.md", "/ext/references/b.md"],
      ]),
      fragment: "x",
    });

    expect(line).toBe("Skill extensions from /ext: adding references/a.md, references/b.md, a SKILL.md fragment.");
    expect(line).not.toContain("\n");
  });

  test("says when the directory adds nothing", () => {
    expect(describeSkillExtensions({ dir: "/ext", references: new Map() })).toBe(
      "Skill extensions from /ext: adding nothing.",
    );
  });
});

describe("staging with a skill extension", () => {
  const CORE_SKILL_MD = "# Core skill\n\nRead references/cli.md.\n";

  /** A skill package holding every staged entry, the shape of packages/skill. */
  function writeSkill(): string {
    write("skill/dist/install.js", "console.log('install');\n");
    write("skill/plugins/claude-code/.claude-plugin/plugin.json", "{}\n");
    write("skill/SKILL.md", CORE_SKILL_MD);
    write("skill/references/cli.md", "# core cli\n");
    write("skill/package.json", '{ "type": "module" }\n');
    return join(root, "skill");
  }

  /** The extension at the fixture directory, read against the fake skill's own references. */
  function fixtureExtension(skill: string): SkillExtensions {
    const extensions = readSkillExtensions({ [SKILL_EXTENSIONS_VAR]: FIXTURE_DIR }, join(skill, "references"));
    if (!extensions) throw new Error("expected the fixture extension");
    return extensions;
  }

  /** Every staged file, as path -> content. */
  function staged(resourceDir: string): Record<string, string> {
    return Object.fromEntries(
      listFilesRecursive(resourceDir)
        .sort()
        .map((rel) => [rel, readFileSync(join(resourceDir, rel), "utf8")]),
    );
  }

  test("without an extension, stages exactly the skill package's own files", () => {
    const skill = writeSkill();

    const changed = stageSkillResources(skill, join(root, "resources"));

    expect(changed).toBe(5);
    expect(staged(join(root, "resources"))).toEqual({
      "dist/install.js": "console.log('install');\n",
      "package.json": '{ "type": "module" }\n',
      "references/cli.md": "# core cli\n",
      "plugins/claude-code/.claude-plugin/plugin.json": "{}\n",
      "SKILL.md": buildSkillMd(CORE_SKILL_MD),
    });
  });

  test("with the fixture, adds its reference and ends SKILL.md with its fragment", () => {
    const skill = writeSkill();
    const fragment = readFileSync(join(FIXTURE_DIR, "SKILL.md"), "utf8");

    stageSkillResources(skill, join(root, "resources"), fixtureExtension(skill));

    expect(staged(join(root, "resources"))).toEqual({
      "dist/install.js": "console.log('install');\n",
      "package.json": '{ "type": "module" }\n',
      "references/cli.md": "# core cli\n",
      "references/fixture-guide.md": readFileSync(join(FIXTURE_DIR, "references", "fixture-guide.md"), "utf8"),
      "plugins/claude-code/.claude-plugin/plugin.json": "{}\n",
      "SKILL.md": buildSkillMd(`${CORE_SKILL_MD}\n${fragment}`),
    });
  });

  test("a plain run after a run with the fixture restores core's staging", () => {
    const skill = writeSkill();
    stageSkillResources(skill, join(root, "plain"));
    stageSkillResources(skill, join(root, "resources"), fixtureExtension(skill));

    const changed = stageSkillResources(skill, join(root, "resources"));

    // One file removed, one rewritten.
    expect(changed).toBe(2);
    expect(staged(join(root, "resources"))).toEqual(staged(join(root, "plain")));
    expect(existsSync(join(root, "resources", "references", "fixture-guide.md"))).toBe(false);
  });

  test("a run with the same inputs rewrites nothing and preserves every mtime", () => {
    const skill = writeSkill();
    const resources = join(root, "resources");
    const extensions = fixtureExtension(skill);
    stageSkillResources(skill, resources, extensions);
    const files = listFilesRecursive(resources);
    for (const rel of files) setMtime(join(resources, rel), 1_000);

    const changed = stageSkillResources(skill, resources, extensions);

    expect(changed).toBe(0);
    expect(files.map((rel) => statSync(join(resources, rel)).mtimeMs)).toEqual(files.map(() => 1_000_000));
  });

  test("a plain run over a plain staging also rewrites nothing", () => {
    const skill = writeSkill();
    stageSkillResources(skill, join(root, "resources"));

    expect(stageSkillResources(skill, join(root, "resources"))).toBe(0);
  });

  test("never stages a dot-entry of the extension", () => {
    const skill = writeSkill();
    write("ext/.DS_Store", "x");
    write("ext/references/.DS_Store", "x");
    write("ext/references/extra.md", "# extra\n");

    stageSkillResources(skill, join(root, "resources"), readExtension(join(root, "ext")));

    expect(Object.keys(staged(join(root, "resources"))).filter((rel) => rel.includes(".DS_Store"))).toEqual([]);
    expect(staged(join(root, "resources"))["references/extra.md"]).toBe("# extra\n");
  });

  test("an extension without a fragment leaves SKILL.md as core's", () => {
    const skill = writeSkill();
    write("ext/references/extra.md", "# extra\n");

    stageSkillResources(skill, join(root, "resources"), readExtension(join(root, "ext")));

    expect(staged(join(root, "resources"))["SKILL.md"]).toBe(buildSkillMd(CORE_SKILL_MD));
    expect(staged(join(root, "resources"))["references/extra.md"]).toBe("# extra\n");
  });

  test("an extension without references leaves references as core's", () => {
    const skill = writeSkill();
    write("ext/SKILL.md", "More guidance.\n");

    stageSkillResources(skill, join(root, "resources"), readExtension(join(root, "ext")));

    expect(Object.keys(staged(join(root, "resources"))).filter((rel) => rel.startsWith("references/"))).toEqual([
      "references/cli.md",
    ]);
    expect(staged(join(root, "resources"))["SKILL.md"]).toBe(buildSkillMd(`${CORE_SKILL_MD}\nMore guidance.\n`));
  });

  test("refuses to stage an added reference over one of core's", () => {
    const skill = writeSkill();
    const clashing: SkillExtensions = {
      dir: join(root, "ext"),
      references: new Map([["cli.md", join(root, "ext", "references", "cli.md")]]),
    };

    expect(() => stagedSources("references", skill, clashing)).toThrow("would replace one of core's references");
  });

  test("leaves entries other than references and SKILL.md as core's", () => {
    const skill = writeSkill();
    const extensions = fixtureExtension(skill);

    for (const entry of ["dist", "plugins", "package.json"]) {
      expect(stagedSources(entry, skill, extensions)).toEqual(stagedSources(entry, skill));
    }
  });
});

describe("STAGED_ENTRIES", () => {
  test("matches the files packages/skill declares as its shipped artifact", () => {
    const skillPkg = JSON.parse(
      readFileSync(join(import.meta.dir, "..", "packages", "skill", "package.json"), "utf8"),
    ) as { files: string[] };

    // package.json itself is staged beyond the published `files` list, purely
    // for its `"type": "module"` marker (see the script's module doc).
    expect(STAGED_ENTRIES.filter((entry) => entry !== "package.json").sort()).toEqual(
      [...skillPkg.files].sort(),
    );
    expect(STAGED_ENTRIES).toContain("package.json");
  });
});

describe("check-binary-arch.sh", () => {
  const script = join(import.meta.dir, "check-binary-arch.sh");
  let dir: string;
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "arch-check-"));
  });
  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  // Minimal 64-byte little-endian ELF64 executable header with the given e_machine.
  function elf(machine: number): Buffer {
    const h = Buffer.alloc(64);
    h.write("\x7fELF", 0, "latin1");
    h[4] = 2;
    h[5] = 1;
    h[6] = 1;
    h.writeUInt16LE(2, 16);
    h.writeUInt16LE(machine, 18);
    h.writeUInt32LE(1, 20);
    h.writeBigUInt64LE(0x400000n, 24);
    h.writeBigUInt64LE(64n, 32);
    h.writeUInt16LE(64, 52);
    h.writeUInt16LE(56, 54);
    h.writeUInt16LE(64, 58);
    return h;
  }

  function check(machine: number, triple: string): number {
    const bin = join(dir, "bin");
    writeFileSync(bin, elf(machine));
    return Bun.spawnSync(["bash", script, bin, triple]).exitCode;
  }

  test("accepts an ARM64 ELF for the aarch64 Linux target", () => {
    expect(check(0xb7, "aarch64-unknown-linux-gnu")).toBe(0);
  });

  test("rejects an x86-64 ELF for the aarch64 Linux target", () => {
    expect(check(0x3e, "aarch64-unknown-linux-gnu")).toBe(1);
  });

  test("rejects an ARM64 ELF for the x86-64 Linux target", () => {
    expect(check(0xb7, "x86_64-unknown-linux-gnu")).toBe(1);
  });

  test("accepts an x86-64 ELF for the x86-64 Linux target", () => {
    expect(check(0x3e, "x86_64-unknown-linux-gnu")).toBe(0);
  });
});

// SKILL.md asks for a minimum CLI version, stamped at build time from the
// workspace version. These guard that the stamped minimum and the CLI built
// from the same revision can satisfy each other.
describe("minimum CLI version stamped into SKILL.md", () => {
  const repoRoot = join(import.meta.dir, "..");
  const skillDir = join(repoRoot, "packages", "skill");

  const stagedSkillMd = (version: string): string => {
    const source = stagedSources("SKILL.md", skillDir, undefined, version).get("")!;
    if (!("bytes" in source)) throw new Error("SKILL.md was not stamped");
    return Buffer.from(source.bytes).toString("utf8");
  };

  /** Every version the staged skill names as its minimum. */
  const stampedMinimums = (text: string): string[] =>
    [...text.matchAll(/version \*\*(\S+) or newer\*\*/g)].map((m) => m[1]!);

  test("the CLI crate is versioned by the workspace, so the workspace version is the CLI version", () => {
    expect(readFileSync(join(repoRoot, "packages", "cli", "Cargo.toml"), "utf8")).toMatch(
      /^version\.workspace\s*=\s*true/m,
    );
  });

  test("the staged skill asks for a minimum the workspace CLI satisfies", () => {
    const cli = workspaceVersion(repoRoot);
    const text = stagedSkillMd(cli);
    expect(text).not.toContain(MIN_CLI_VERSION_PLACEHOLDER);
    const minimums = stampedMinimums(text);
    expect(minimums.length).toBeGreaterThan(0);
    for (const minimum of minimums) {
      expect(cliSatisfies(cli, minimum)).toBe(true);
    }
  });

  test("a skill stamped newer than its CLI is not satisfied", () => {
    const [major, minor, patch] = workspaceVersion(repoRoot).split(".").map(Number);
    const newer = `${major}.${minor}.${patch! + 1}`;
    for (const minimum of stampedMinimums(stagedSkillMd(newer))) {
      expect(cliSatisfies(workspaceVersion(repoRoot), minimum)).toBe(false);
    }
  });

  test("an old CLI does not satisfy the stamped minimum, numerically not lexically", () => {
    expect(cliSatisfies("0.2.8", "0.3.10")).toBe(false);
    expect(cliSatisfies("0.3.9", "0.3.10")).toBe(false);
    expect(cliSatisfies("0.3.10", "0.3.9")).toBe(true);
    expect(cliSatisfies("0.3.10", "0.3.10")).toBe(true);
  });

  test("stamping fails loudly when the source has no placeholder or the version is malformed", () => {
    expect(() => stampMinCliVersion("no placeholder here", "0.3.10")).toThrow();
    expect(() => stampMinCliVersion(MIN_CLI_VERSION_PLACEHOLDER, "latest")).toThrow();
  });

  test("the unstamped source keeps the placeholder, so only a build produces a minimum", () => {
    expect(readFileSync(join(skillDir, "SKILL.md"), "utf8")).toContain(MIN_CLI_VERSION_PLACEHOLDER);
  });
});

describe("skill_digest stamped into built SKILL.md", () => {
  const repoRoot = join(import.meta.dir, "..");
  const skillDir = join(repoRoot, "packages", "skill");

  const stagedSkillMd = (dir: string, version?: string): string => {
    const source = stagedSources("SKILL.md", dir, undefined, version).get("")!;
    if (!("bytes" in source)) throw new Error("SKILL.md was not built");
    return Buffer.from(source.bytes).toString("utf8");
  };

  test("the built SKILL.md carries a skill_digest in its front matter matching the file without that field", () => {
    const built = stagedSkillMd(skillDir, workspaceVersion(repoRoot));
    const digest = readSkillDigest(built);

    expect(digest).toBeDefined();
    expect(digest).toMatch(/^[0-9a-f]{64}$/);
    expect(digest).toBe(computeSkillDigest(built));
  });

  test("editing SKILL.md changes the built skill_digest", () => {
    write("edited-skill/SKILL.md", "# NodeSpace Skill\n\nOriginal copy.\n");
    const before = readSkillDigest(stagedSkillMd(join(root, "edited-skill")));

    write("edited-skill/SKILL.md", "# NodeSpace Skill\n\nUpdated copy.\n");
    const after = readSkillDigest(stagedSkillMd(join(root, "edited-skill")));

    expect(before).toBeDefined();
    expect(after).toBeDefined();
    expect(after).not.toBe(before);
  });

  test("appending a skill extension fragment changes the built skill_digest", () => {
    write("ext-skill/SKILL.md", "# NodeSpace Skill\n\nBase.\n");
    write("ext/SKILL.md", "## Extra\n");
    const plain = stagedSources("SKILL.md", join(root, "ext-skill")).get("")!;
    const withExt = stagedSources(
      "SKILL.md",
      join(root, "ext-skill"),
      readExtension(join(root, "ext")),
    ).get("")!;
    if (!("bytes" in plain) || !("bytes" in withExt)) throw new Error("SKILL.md was not built");

    const plainText = Buffer.from(plain.bytes).toString("utf8");
    const extText = Buffer.from(withExt.bytes).toString("utf8");

    expect(readSkillDigest(plainText)).toBe(computeSkillDigest(plainText));
    expect(readSkillDigest(extText)).toBe(computeSkillDigest(extText));
    expect(readSkillDigest(extText)).not.toBe(readSkillDigest(plainText));
  });
});
