/**
 * The prerequisites of the quick Windows cross-build (`bun run
 * build:windows:quick`) and the command that installs each one. The build's
 * preflight and `bun run setup:windows-build` both read this list, so what the
 * build reports missing is exactly what the setup command installs.
 */

export const TARGET = 'x86_64-pc-windows-msvc';

/** Raw facts the probes collect, kept apart from the pure logic below so the
 * logic is testable with synthetic input. */
export interface PrereqFacts {
  hasCargoXwin: boolean;
  hasLlvm: boolean;
  hasLldLink: boolean;
  hasNinja: boolean;
  hasMakensis: boolean;
  /** `null` means rustup itself isn't installed/runnable, which is a
   * different problem than "installed but missing the target". */
  installedRustTargets: string[] | null;
}

export interface Prerequisite {
  name: string;
  /** Why the build needs it. */
  reason: string;
  isPresent: (facts: PrereqFacts) => boolean;
  /** The install command as an argument list, or `null` when it cannot be run
   * for the user (rustup itself). */
  install: string[] | null;
  /** What to tell the person when `install` is `null`. */
  manualHint?: string;
  /** One-line statement of what is missing, shown by the build preflight. */
  problem: string;
}

export const PREREQUISITES: Prerequisite[] = [
  {
    name: 'cargo-xwin',
    reason: 'cross-compiles Rust and C to the MSVC target',
    problem: 'cargo-xwin is not installed.',
    isPresent: (f) => f.hasCargoXwin,
    install: ['cargo', 'install', '--locked', 'cargo-xwin'],
  },
  {
    name: 'llvm (clang-cl)',
    reason: 'the C/C++ cross-compiler cargo-xwin uses',
    problem: 'llvm (clang-cl) is not installed, or not installed via Homebrew.',
    isPresent: (f) => f.hasLlvm,
    install: ['brew', 'install', 'llvm'],
  },
  {
    // Homebrew's llvm formula no longer bundles LLD; cargo-xwin's linker step
    // (-fuse-ld=lld-link) needs it on PATH.
    name: 'lld-link',
    reason: "the linker, a Homebrew formula separate from llvm",
    problem: 'lld-link is not installed.',
    isPresent: (f) => f.hasLldLink,
    install: ['brew', 'install', 'lld'],
  },
  {
    // llama-cpp-sys-2 forces the Ninja generator when cross-compiling, with no
    // Unix Makefiles fallback.
    name: 'ninja',
    reason: "llama-cpp-sys-2's CMake build forces the Ninja generator",
    problem: 'ninja is not installed.',
    isPresent: (f) => f.hasNinja,
    install: ['brew', 'install', 'ninja'],
  },
  {
    // Tauri's NSIS bundler shells out to makensis as its last step. The
    // Homebrew formula is `makensis`, not `nsis`.
    name: 'makensis (NSIS)',
    reason: "Tauri's NSIS bundler runs it to produce the installer",
    problem: 'makensis (NSIS) is not installed.',
    isPresent: (f) => f.hasMakensis,
    install: ['brew', 'install', 'makensis'],
  },
];

const RUSTUP_MISSING: Prerequisite = {
  name: 'rustup',
  reason: 'manages the Windows Rust target',
  problem: 'rustup is not installed or not on PATH.',
  isPresent: (f) => f.installedRustTargets !== null,
  install: null,
  manualHint: 'Install from: https://rustup.rs',
};

const RUST_TARGET: Prerequisite = {
  name: `Rust target ${TARGET}`,
  reason: 'the compile target',
  problem: `Rust target ${TARGET} is not installed.`,
  isPresent: (f) => f.installedRustTargets?.includes(TARGET) ?? false,
  install: ['rustup', 'target', 'add', TARGET],
};

/** Every prerequisite that `facts` shows missing, in install order. */
export function missingPrerequisiteList(facts: PrereqFacts): Prerequisite[] {
  const missing = PREREQUISITES.filter((p) => !p.isPresent(facts));
  if (facts.installedRustTargets === null) missing.push(RUSTUP_MISSING);
  else if (!RUST_TARGET.isPresent(facts)) missing.push(RUST_TARGET);
  return missing;
}

/** Human-readable description of one missing prerequisite. */
export function describeMissing(p: Prerequisite): string {
  const how = p.install ? `Install with: ${p.install.join(' ')}` : (p.manualHint ?? '');
  return `${p.problem}\n    ${how}`;
}
