#!/usr/bin/env bun
/**
 * Make the upgrade fixtures: one database for each supported earlier release,
 * made by running that release, never by editing a database by hand.
 *
 * For each release in `packages/core/shape-record/releases.json` at or above
 * the floor of this build (`current.json`), the script downloads that
 * release's `nodespaced` and `nodespace` for this machine from its GitHub
 * release and checks them against the release's `SHA256SUMS`. It starts the
 * daemon in a scratch home (`HOME`, `NODESPACE_HOME`, the socket and the
 * database all redirected, and no model loaded), writes the content below
 * through that release's own command line, stops the daemon, folds the
 * write-ahead log into the file and writes the database gzipped to
 * `packages/core/shape-record/fixtures/<release>.sqlite.gz`.
 *
 * `fixtures/manifest.json` records, for each fixture, the release, its level
 * and shape hash, and the content the end-to-end upgrade test checks after an
 * upgrade: each node written and the built-in skill the person edited.
 * The upgrade tests live in `packages/daemon/tests/it/upgrade_fixtures.rs`,
 * and `bun run shape:check` fails while an upgrade step has no fixture of the
 * release before it.
 *
 * Usage: `bun run upgrade:fixtures` (every supported release) or
 * `bun run upgrade:fixtures 0.3.17` (one).
 */

import { $ } from 'bun';
import { createHash } from 'crypto';
import { Database } from 'bun:sqlite';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
  chmodSync,
  openSync
} from 'fs';
import { tmpdir, platform, arch } from 'os';
import { join } from 'path';

const ROOT = join(import.meta.dir, '..');
const RECORD = join(ROOT, 'packages', 'core', 'shape-record');
export const FIXTURES = join(RECORD, 'fixtures');
const REPO = 'NodeSpaceAI/nodespace-core';
const STARTUP_TIMEOUT_MS = 60_000;

export interface Release {
  name: string;
  level: number;
  floor: number;
  hash: string;
}

export interface FixtureNode {
  id: string;
  nodeType: string;
  content: string;
  /** The node it was created under, when it was. */
  parent?: string;
  /** The status it was set to, when it was. */
  status?: string;
}

export interface FixtureReply {
  id: string;
  content: string;
}

export interface FixtureComment {
  id: string;
  /** The node the comment is on. */
  on: string;
  content: string;
  /** The replies to it, in the order they were written. */
  replies: FixtureReply[];
}

export interface Fixture {
  release: string;
  level: number;
  hash: string;
  file: string;
  /** Every node the script wrote, with the content it should still hold. */
  nodes: FixtureNode[];
  /** The built-in skill the person edited, with their content. */
  editedSeed: FixtureNode;
  /** The comments the script wrote. */
  comments: FixtureComment[];
}

/** The releases a database of which this build still upgrades: at or above
 * the floor, and at or below the build's level. */
export function supportedReleases(
  releases: Release[],
  current: { level: number; floor: number }
): Release[] {
  return releases.filter((r) => r.level >= current.floor && r.level <= current.level);
}

/** The release asset suffix for this machine. */
export function assetTarget(os: string, cpu: string): string {
  if (os === 'darwin' && cpu === 'arm64') return 'aarch64-apple-darwin';
  if (os === 'linux' && cpu === 'x64') return 'x86_64-unknown-linux-gnu';
  if (os === 'linux' && cpu === 'arm64') return 'aarch64-unknown-linux-gnu';
  throw new Error(`no release binaries are published for ${os} ${cpu}`);
}

/** The id a command line prints for the node it created or read: the value
 * of its `id:` line. */
export function idFrom(output: string): string {
  const line = output.split('\n').find((l) => /^id:\s/.test(l));
  if (!line) throw new Error(`no id in:\n${output}`);
  return line.replace(/^id:\s+/, '').trim();
}

/** The id a comment write prints for the comment or reply it made: the
 * first id in `Added comment <id> on node <id>` or `Added reply <id> to
 * comment <id>`. */
export function writtenIdFrom(output: string): string {
  const id = output.match(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/);
  if (!id) throw new Error(`no id in:\n${output}`);
  return id[0];
}

/** The version a command line prints for a node: its `version:` line. */
export function versionFrom(output: string): number {
  const line = output.split('\n').find((l) => /^version:\s/.test(l));
  if (!line) throw new Error(`no version in:\n${output}`);
  return Number(line.replace(/^version:\s+/, '').trim());
}

/** Merge `fixture` into the manifest's list, replacing the same release's
 * entry, in release order. */
export function withFixture(fixtures: Fixture[], fixture: Fixture, order: string[]): Fixture[] {
  return [...fixtures.filter((f) => f.release !== fixture.release), fixture].sort(
    (a, b) => order.indexOf(a.release) - order.indexOf(b.release)
  );
}

function readJson<T>(path: string): T {
  return JSON.parse(readFileSync(path, 'utf8')) as T;
}

/** Download the release's daemon and command line into a new, empty folder
 * and check them against its published checksums. */
async function download(release: string, target: string): Promise<{ daemon: string; cli: string }> {
  const dir = mkdtempSync(join(tmpdir(), `nodespace-release-${release}-`));
  const daemon = `nodespaced-${target}`;
  const cli = `nodespace-${target}`;
  await $`gh release download v${release} --repo ${REPO} --dir ${dir} --pattern ${daemon} --pattern ${cli} --pattern SHA256SUMS`.quiet();
  const sums = new Map(
    readFileSync(join(dir, 'SHA256SUMS'), 'utf8')
      .split('\n')
      .filter(Boolean)
      .map((line) => {
        const [sum, name] = line.trim().split(/\s+/);
        return [name.replace(/^\*/, ''), sum] as const;
      })
  );
  for (const name of [daemon, cli]) {
    const actual = createHash('sha256')
      .update(readFileSync(join(dir, name)))
      .digest('hex');
    if (sums.get(name) !== actual) {
      throw new Error(`${name} of ${release} does not match its published checksum`);
    }
    chmodSync(join(dir, name), 0o755);
  }
  return { daemon: join(dir, daemon), cli: join(dir, cli) };
}

/** The scratch environment both of a release's programs run in, so nothing
 * reaches the person's own home, socket or database. */
function scratchEnv(scratch: string): Record<string, string> {
  return {
    PATH: process.env.PATH ?? '/usr/bin:/bin',
    HOME: join(scratch, 'home'),
    NODESPACE_HOME: join(scratch, 'nodespace'),
    NODESPACED_SOCKET: join(scratch, 'daemon.sock'),
    NODESPACED_DB_PATH: join(scratch, 'database', 'nodespace.db'),
    // A FIFO nobody writes to: the daemon serves without loading a model.
    NODESPACED_MODEL_PATH: join(scratch, 'model.gguf'),
    RUST_LOG: 'info'
  };
}

async function waitForSocket(socket: string, daemon: ReturnType<typeof Bun.spawn>, log: string) {
  const deadline = Date.now() + STARTUP_TIMEOUT_MS;
  while (!existsSync(socket)) {
    if (daemon.exitCode !== null) {
      throw new Error(`the daemon exited before serving:\n${readFileSync(log, 'utf8')}`);
    }
    if (Date.now() > deadline) throw new Error(`the daemon never served:\n${readFileSync(log, 'utf8')}`);
    await Bun.sleep(100);
  }
}

/** Write the fixture's content through the release's own command line. */
async function writeContent(
  cli: string,
  env: Record<string, string>
): Promise<{ nodes: FixtureNode[]; editedSeed: FixtureNode; comments: FixtureComment[] }> {
  const run = async (args: string[]) => {
    const out = await $`${cli} ${args}`.env(env).quiet().nothrow();
    if (out.exitCode !== 0) {
      throw new Error(`nodespace ${args.join(' ')} failed:\n${out.stderr}${out.stdout}`);
    }
    return out.stdout.toString();
  };
  const nodes: FixtureNode[] = [];
  const create = async (nodeType: string, content: string, parent?: string) => {
    const where = parent ? ['--parent', parent] : [];
    const id = idFrom(
      await run(['node', 'create', '--type', nodeType, '--content', content, ...where])
    );
    nodes.push({ id, nodeType, content, ...(parent ? { parent } : {}) });
    return id;
  };

  const page = await create('text', 'Upgrade fixture page');
  await create('text', 'A first child of the page', page);
  await create('text', 'A second child, with a [link](https://example.com)', page);
  const task = await create('task', 'An upgrade fixture task');
  await run(['node', 'set-status', task, 'in_progress', '--version', '1']);
  nodes[nodes.length - 1].status = 'in_progress';
  const comment: FixtureComment = {
    id: '',
    on: page,
    content: 'A comment on the page',
    replies: []
  };
  comment.id = writtenIdFrom(
    await run(['comment', 'add', comment.on, '--content', comment.content])
  );
  // Replies, which this build keeps as comments that reply to the comment.
  for (const content of ['A first reply', 'A second reply']) {
    const id = writtenIdFrom(await run(['comment', 'reply', comment.id, '--content', content]));
    comment.replies.push({ id, content });
  }

  // A built-in skill the person edited: its content is theirs from here on.
  const skill = idFrom(await run(['query', '--type', 'skill', '--limit', '1']));
  const version = versionFrom(await run(['node', 'get', skill]));
  const edited = 'A built-in skill the person rewrote';
  await run(['node', 'update', skill, '--version', String(version), '--content', edited]);
  return {
    nodes,
    editedSeed: { id: skill, nodeType: 'skill', content: edited },
    comments: [comment]
  };
}

/** Make the fixture of one release and return its manifest entry. */
async function makeFixture(release: Release, target: string): Promise<Fixture> {
  const { daemon, cli } = await download(release.name, target);
  const scratch = mkdtempSync(join(tmpdir(), `nodespace-fixture-${release.name}-`));
  try {
    for (const dir of ['home', 'nodespace', 'database']) mkdirSync(join(scratch, dir));
    await $`mkfifo ${join(scratch, 'model.gguf')}`;
    const env = scratchEnv(scratch);
    const log = join(scratch, 'daemon.log');
    const out = openSync(log, 'w');
    const proc = Bun.spawn([daemon], { env, stdout: out, stderr: out, stdin: 'ignore' });
    let content;
    try {
      await waitForSocket(env.NODESPACED_SOCKET, proc, log);
      content = await writeContent(cli, env);
    } finally {
      proc.kill('SIGTERM');
      await proc.exited;
    }

    // Fold the write-ahead log into the file, so the fixture is one file.
    const db = new Database(env.NODESPACED_DB_PATH);
    db.run('PRAGMA wal_checkpoint(TRUNCATE)');
    db.close();
    const file = `${release.name}.sqlite.gz`;
    writeFileSync(
      join(FIXTURES, file),
      Bun.gzipSync(readFileSync(env.NODESPACED_DB_PATH), { level: 9 })
    );
    return {
      release: release.name,
      level: release.level,
      hash: release.hash,
      file,
      ...content
    };
  } finally {
    rmSync(scratch, { recursive: true, force: true });
    rmSync(join(daemon, '..'), { recursive: true, force: true });
  }
}

async function main() {
  const { releases } = readJson<{ releases: Release[] }>(join(RECORD, 'releases.json'));
  const current = readJson<{ level: number; floor: number }>(join(RECORD, 'current.json'));
  const wanted = process.argv.slice(2);
  const supported = supportedReleases(releases, current);
  const chosen = wanted.length
    ? supported.filter((r) => wanted.includes(r.name))
    : supported;
  for (const name of wanted) {
    if (!chosen.some((r) => r.name === name)) {
      throw new Error(`${name} is not a supported earlier release: ${supported.map((r) => r.name).join(', ')}`);
    }
  }
  const target = assetTarget(platform(), arch());
  mkdirSync(FIXTURES, { recursive: true });
  const manifestPath = join(FIXTURES, 'manifest.json');
  let fixtures: Fixture[] = existsSync(manifestPath)
    ? readJson<{ fixtures: Fixture[] }>(manifestPath).fixtures
    : [];
  // A fixture of a release this build no longer upgrades is deleted.
  for (const stale of fixtures.filter((f) => !supported.some((r) => r.name === f.release))) {
    rmSync(join(FIXTURES, stale.file), { force: true });
    console.log(`deleted the fixture of ${stale.release}, below the floor`);
  }
  fixtures = fixtures.filter((f) => supported.some((r) => r.name === f.release));
  for (const release of chosen) {
    console.log(`making the fixture of ${release.name} (level ${release.level})`);
    fixtures = withFixture(
      fixtures,
      await makeFixture(release, target),
      releases.map((r) => r.name)
    );
    writeFileSync(manifestPath, JSON.stringify({ fixtures }, null, 2) + '\n');
  }
  console.log(`wrote ${chosen.length} fixture(s) to packages/core/shape-record/fixtures`);
}

if (import.meta.main) {
  await main();
}
