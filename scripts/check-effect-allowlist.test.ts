// Covers the effect allowlist check (scripts/check-effect-allowlist.ts).
// Detection tests run text that must and must not count as an effect; the
// comparison tests cover a new effect, a removed one and the allowlist's own
// rules. The real-repo block at the bottom is the enforcement path (`bun run
// test:scripts`, so every merge gate) and throws the same actionable message
// the CLI prints.
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { describe, expect, test } from "bun:test";
import {
  EFFECT_ALLOWLIST,
  MAX_STATE_WRITING_EFFECTS,
  allowlistProblems,
  check,
  compare,
  failureMessage,
  findEffects,
  isScanned,
  listScannedFiles,
  type AllowlistEntry,
} from "./check-effect-allowlist";

const FILE = "packages/desktop-app/src/lib/components/a.svelte";
const entry = (file: string, count: number): AllowlistEntry => ({
  file,
  effects: Array.from({ length: count }, () => ({ drives: "the DOM" })),
});

describe("what counts as an effect", () => {
  test("counts effect, pre-effect and root-effect calls with their lines", () => {
    const text = ["<script>", "  $effect(() => {});", "  $effect.pre(() => {});", "  const stop = $effect.root(() => {});", "</script>"].join("\n");
    expect(findEffects(FILE, text).map((c) => [c.line, c.call])).toEqual([
      [2, "$effect("],
      [3, "$effect.pre("],
      [4, "$effect.root("],
    ]);
  });

  test("a call split from its parenthesis still counts", () => {
    expect(findEffects(FILE, "$effect (() => {});")).toHaveLength(1);
  });

  test("line, block and HTML comments are not counted", () => {
    const text = [
      "// $effect(() => {});",
      "/** Call from `$effect(() => pin(id))`.",
      " * $effect.pre(() => {}) */",
      "<!-- $effect(() => {}) -->",
      "<!--",
      "  $effect(() => {})",
      "-->",
    ].join("\n");
    expect(findEffects(FILE, text)).toEqual([]);
  });

  test("a string or template literal naming an effect is not counted", () => {
    const text = ["const a = '$effect(() => {})';", 'const b = "$effect.pre(";', "const c = `", "$effect(() => {})", "`;"].join("\n");
    expect(findEffects("packages/desktop-app/src/lib/a.ts", text)).toEqual([]);
  });

  test("a URL's slashes in a string do not hide the effect after it", () => {
    const text = 'const u = "https://example.com"; $effect(() => {});';
    expect(findEffects("packages/desktop-app/src/lib/a.ts", text)).toHaveLength(1);
  });

  test("an apostrophe in markup text blanks its line only", () => {
    const text = ["<p>Don't wait</p>", "<script>", "  $effect(() => {});", "</script>"].join("\n");
    expect(findEffects(FILE, text).map((c) => c.line)).toEqual([3]);
  });

  test("other $effect members and similar names are not effects", () => {
    expect(findEffects(FILE, "if ($effect.tracking()) {}\nconst n = $effect.pending();")).toEqual([]);
    expect(findEffects(FILE, "const y = effect(() => {});")).toEqual([]);
    expect(findEffects(FILE, "const z = my$effect(1);")).toEqual([]);
  });
});

describe("scope", () => {
  test("test files and other packages are out of scope", () => {
    expect(isScanned("packages/desktop-app/src/tests/a.ts")).toBe(false);
    expect(isScanned("packages/desktop-app/src/lib/a.test.ts")).toBe(false);
    expect(isScanned("packages/desktop-app/src/lib/a.test.svelte.ts")).toBe(false);
    expect(isScanned("packages/desktop-app/src/lib/__tests__/a.svelte")).toBe(false);
    expect(isScanned("packages/core/src/a.ts")).toBe(false);
    expect(isScanned("packages/desktop-app/src/lib/a.css")).toBe(false);

    expect(isScanned("packages/desktop-app/src/lib/a.svelte")).toBe(true);
    expect(isScanned("packages/desktop-app/src/lib/a.svelte.ts")).toBe(true);
  });
});

describe("comparing with the allowlist", () => {
  const calls = (file: string, lines: number[]) => lines.map((line) => ({ file, line, call: "$effect(" }));

  test("an effect in a file with no entry fails, naming file and line", () => {
    const problems = compare(calls(FILE, [12]), []);
    expect(problems).toEqual([{ kind: "uncovered", file: FILE, allowed: 0, calls: calls(FILE, [12]) }]);
    expect(failureMessage(problems)).toContain(`${FILE}:12`);
  });

  test("a new effect beyond a file's count fails", () => {
    const problems = compare(calls(FILE, [3, 9]), [entry(FILE, 1)]);
    expect(problems).toHaveLength(1);
    expect(failureMessage(problems)).toContain(`${FILE}:9`);
  });

  test("an effect that moved within its file passes", () => {
    expect(compare(calls(FILE, [40]), [entry(FILE, 1)])).toEqual([]);
  });

  test("an entry whose file lost an effect is stale", () => {
    const problems = compare(calls(FILE, [3]), [entry(FILE, 2)]);
    expect(problems).toEqual([{ kind: "stale", file: FILE, allowed: 2, found: 1 }]);
    expect(failureMessage(problems)).toContain("stale entry");
  });

  test("an entry whose file has no effects, or is gone, is stale", () => {
    expect(compare([], [entry(FILE, 1)])).toEqual([{ kind: "stale", file: FILE, allowed: 1, found: 0 }]);
  });

  test("no problems gives no message", () => {
    expect(failureMessage([])).toBeNull();
  });
});

describe("the allowlist's own rules", () => {
  test("an effect with no external system fails", () => {
    const list: AllowlistEntry[] = [{ file: FILE, effects: [{ drives: " " }] }];
    expect(allowlistProblems(list)).toHaveLength(1);
  });

  test("a state-writing effect needs a reason", () => {
    const list: AllowlistEntry[] = [{ file: FILE, effects: [{ drives: "none", writesState: "" }] }];
    expect(allowlistProblems(list)).toHaveLength(1);
  });

  test("a file listed twice, or listing nothing, fails", () => {
    expect(allowlistProblems([entry(FILE, 1), entry(FILE, 1)])).toHaveLength(1);
    expect(allowlistProblems([entry(FILE, 0)])).toHaveLength(1);
  });

  test("more state-writing effects than the cap fails", () => {
    const writing = { drives: "none", writesState: "writes state" };
    const list: AllowlistEntry[] = [{ file: FILE, effects: Array.from({ length: MAX_STATE_WRITING_EFFECTS + 1 }, () => writing) }];
    expect(allowlistProblems(list)).toHaveLength(1);
    expect(allowlistProblems([{ file: FILE, effects: Array.from({ length: MAX_STATE_WRITING_EFFECTS }, () => writing) }])).toEqual([]);
  });

  test("the cap counts an effect flagged through a same-file helper", () => {
    const helper = { drives: "none", writesState: "writes reactive state through closeAdd; stays: a design decision is needed" };
    const full = Array.from({ length: MAX_STATE_WRITING_EFFECTS }, () => helper);
    expect(allowlistProblems([{ file: FILE, effects: full }])).toEqual([]);
    expect(allowlistProblems([{ file: FILE, effects: [...full, helper] }])).toHaveLength(1);
  });

  test("the committed allowlist flags the state written through same-file helpers", () => {
    const flagged = (file: string) =>
      EFFECT_ALLOWLIST.find((e) => e.file.endsWith(file))?.effects.filter((x) => x.writesState?.includes("through")).length;
    expect(flagged("relationship-viewer-modal.svelte")).toBe(1);
    expect(flagged("import-options-modal.svelte")).toBe(1);
    expect(flagged("pane-content.svelte")).toBe(1);
    expect(MAX_STATE_WRITING_EFFECTS).toBe(EFFECT_ALLOWLIST.flatMap((e) => e.effects).filter((x) => x.writesState !== undefined).length);
  });

  test("the committed allowlist is well formed", () => {
    expect(allowlistProblems()).toEqual([]);
    expect(EFFECT_ALLOWLIST.every((e) => e.file.startsWith("packages/desktop-app/src/") && isScanned(e.file))).toBe(true);
  });
});

describe("the repository", () => {
  test("holds exactly the allowlisted effects", () => {
    const files = listScannedFiles();
    expect(files.length).toBeGreaterThan(100);
    const message = failureMessage(check(files));
    if (message) throw new Error(message);
  });
});
