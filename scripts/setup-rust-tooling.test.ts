// Covers scripts/setup-rust-tooling.ts: the pinned releases it installs into
// the repository's `.tools/`, and how it finds the primary checkout that every
// worktree shares them from.
//
// DOM-free on purpose: this file runs under `bun test scripts/`, which
// bypasses the Happy-DOM vitest config (see "Testing a Change in nodespace-core").
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { CMAKE_NO_OPENSSL_VAR, GENERATED_MARKER } from "./gate-sccache";
import { needsInstall, NEXTEST, primaryRootFromCommonDir, releaseFor, SCCACHE, setUpCargoConfig, sha256Hex } from "./setup-rust-tooling";

describe("release pins", () => {
  test("every pinned release has a full SHA-256 and a versioned URL", () => {
    for (const tool of [SCCACHE, NEXTEST]) {
      for (const release of Object.values(tool.releases)) {
        expect(release.sha256).toMatch(/^[0-9a-f]{64}$/);
        expect(release.url).toContain(tool.version);
      }
    }
  });

  test("nextest covers both Mac architectures; sccache only Apple Silicon", () => {
    expect(releaseFor(NEXTEST, "darwin", "arm64")).toBeDefined();
    expect(releaseFor(NEXTEST, "darwin", "x64")).toBeDefined();
    expect(releaseFor(SCCACHE, "darwin", "arm64")).toBeDefined();
    expect(releaseFor(SCCACHE, "darwin", "x64")).toBeUndefined();
    expect(releaseFor(NEXTEST, "linux", "x64")).toBeUndefined();
  });

  test("sha256Hex matches a known digest", () => {
    expect(sha256Hex(new TextEncoder().encode("abc"))).toBe(
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    );
  });
});

describe("primaryRootFromCommonDir", () => {
  test("a worktree's common dir is the primary checkout's .git", () => {
    expect(primaryRootFromCommonDir("/Users/dev/nodespace-core/.git")).toBe("/Users/dev/nodespace-core");
  });

  test("a trailing slash doesn't change the answer", () => {
    expect(primaryRootFromCommonDir("/Users/dev/nodespace-core/.git/")).toBe("/Users/dev/nodespace-core");
  });
});

describe("needsInstall", () => {
  test("installs a missing tool", () => {
    expect(needsInstall(false, null, "0.9.146")).toBe(true);
  });

  test("reinstalls when the pinned version moved past the stamped one", () => {
    expect(needsInstall(true, "0.9.145", "0.9.146")).toBe(true);
  });

  test("reinstalls a binary with no stamp (installed before stamps existed)", () => {
    expect(needsInstall(true, null, "0.9.146")).toBe(true);
  });

  test("leaves an up-to-date tool alone, trailing newline or not", () => {
    expect(needsInstall(true, "0.9.146", "0.9.146")).toBe(false);
    expect(needsInstall(true, "0.9.146\n", "0.9.146")).toBe(false);
  });
});

describe("setUpCargoConfig", () => {
  let checkout: string;
  beforeEach(() => {
    checkout = mkdtempSync(join(tmpdir(), "setup-dev-cache-test-"));
  });
  afterEach(() => {
    rmSync(checkout, { recursive: true, force: true });
  });

  test("writes an executable wrapper into the checkout and a config naming it", () => {
    expect(setUpCargoConfig(checkout, "/repo/.tools")).toBe(true);
    const wrapper = join(checkout, ".cargo", "rustc-wrapper");
    expect(statSync(wrapper).mode & 0o111).not.toBe(0);
    expect(readFileSync(join(checkout, ".cargo", "config.toml"), "utf8")).toContain(`rustc-wrapper = "${wrapper}"`);
  });

  test("keeps llama.cpp off OpenSSL, with no sccache installed and no OpenSSL location", () => {
    setUpCargoConfig(checkout, join(checkout, "no-tools"));
    const config = Bun.TOML.parse(readFileSync(join(checkout, ".cargo", "config.toml"), "utf8")) as {
      env: Record<string, string>;
    };
    expect(config.env[CMAKE_NO_OPENSSL_VAR]).toBe("TRUE");
    // Choosing an installed OpenSSL would tie the build to that machine having it.
    expect(Object.keys(config.env).filter((name) => name.startsWith("OPENSSL"))).toEqual([]);
  });

  test("rewrites its own config on the next install", () => {
    setUpCargoConfig(checkout, "/repo/.tools");
    setUpCargoConfig(checkout, "/elsewhere/.tools");
    expect(readFileSync(join(checkout, ".cargo", "rustc-wrapper"), "utf8")).toContain("/elsewhere/.tools/bin/sccache");
  });

  test("leaves a hand-written config alone and writes no wrapper", () => {
    mkdirSync(join(checkout, ".cargo"));
    const handWritten = '[build]\nrustc-wrapper = "my-own"\n';
    writeFileSync(join(checkout, ".cargo", "config.toml"), handWritten);
    expect(setUpCargoConfig(checkout, "/repo/.tools")).toBe(false);
    expect(readFileSync(join(checkout, ".cargo", "config.toml"), "utf8")).toBe(handWritten);
    expect(readFileSync(join(checkout, ".cargo", "config.toml"), "utf8")).not.toContain(GENERATED_MARKER);
    expect(existsSync(join(checkout, ".cargo", "rustc-wrapper"))).toBe(false);
  });
});

describe("llama.cpp builds cmake has already configured", () => {
  let checkout: string;
  beforeEach(() => {
    checkout = mkdtempSync(join(tmpdir(), "stale-llama-cache-test-"));
  });
  afterEach(() => {
    rmSync(checkout, { recursive: true, force: true });
  });

  function cache(path: string, content: string): string {
    const dir = join(checkout, "target", path, "out", "build");
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "CMakeCache.txt"), content);
    return join(dir, "CMakeCache.txt");
  }

  test("setup removes the caches configured without the switch, in every profile and target", () => {
    const withOpenssl = "OPENSSL_INCLUDE_DIR:PATH=/opt/homebrew/include\n";
    const stale = [
      cache("debug/build/llama-cpp-sys-2-aaa", withOpenssl),
      cache("aarch64-apple-darwin/release/build/llama-cpp-sys-2-bbb", `${CMAKE_NO_OPENSSL_VAR}:UNINITIALIZED=FALSE\n`),
    ];
    const kept = [
      cache("release/build/llama-cpp-sys-2-ccc", `x:STRING=y\n${CMAKE_NO_OPENSSL_VAR}:UNINITIALIZED=TRUE\n`),
      cache("debug/build/another-sys-ddd", withOpenssl),
    ];
    setUpCargoConfig(checkout, "/repo/.tools");
    expect(stale.filter((path) => existsSync(path))).toEqual([]);
    expect(kept.filter((path) => existsSync(path))).toEqual(kept);
  });

  test("a target/ that can't be scanned doesn't fail the setup", () => {
    writeFileSync(join(checkout, "target"), "not a directory");
    expect(setUpCargoConfig(checkout, "/repo/.tools")).toBe(true);
  });

  test("a hand-written config leaves the caches alone", () => {
    mkdirSync(join(checkout, ".cargo"));
    writeFileSync(join(checkout, ".cargo", "config.toml"), "[build]\n");
    const path = cache("debug/build/llama-cpp-sys-2-aaa", "");
    setUpCargoConfig(checkout, "/repo/.tools");
    expect(existsSync(path)).toBe(true);
  });
});

describe("release workflow", () => {
  test("sets the OpenSSL switch for every job", () => {
    const workflow = Bun.YAML.parse(
      readFileSync(join(import.meta.dir, "..", ".github", "workflows", "release.yml"), "utf8"),
    ) as { env?: Record<string, string> };
    expect(workflow.env?.[CMAKE_NO_OPENSSL_VAR]).toBe("TRUE");
  });
});
