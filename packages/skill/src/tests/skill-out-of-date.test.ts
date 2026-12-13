// The note a session start gives when the installed SKILL.md is out of date.
// Two plugin files carry the function that reads `nodespace skill status`: the
// Claude Code plugin's hooks module, and the module the Codex hooks, the Pi
// extension and the OpenCode plugin install. A plugin is installed as files of
// its own and cannot import this package, so each holds a copy, and one table
// of cases runs against both.
import { describe, it, expect } from 'vitest';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import ts from 'typescript';
import { UPDATE_COMMAND, OUT_OF_DATE_TEXT } from '../install.js';

const PACKAGE_ROOT = join(import.meta.dirname, '../..');

const COPIES = {
  'claude-code hooks module': 'plugins/claude-code/hooks/register.ts',
  'shared session module': 'plugins/shared/nodespace-session.ts',
} as const;

type OutOfDateNote = (status: string, harness: string) => string | null;

/** The `outOfDateNote` a plugin file holds between its markers, compiled and ready to call. */
function noteFunctionIn(file: string): OutOfDateNote {
  const source = readFileSync(join(PACKAGE_ROOT, file), 'utf8');
  const body = /\/\/ <out-of-date-note>\n([\s\S]*?)\/\/ <\/out-of-date-note>/.exec(source)?.[1];
  expect(body, `${file} holds no out-of-date-note block`).toBeDefined();
  const js = ts.transpileModule(body!, { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText;
  return new Function(`${js}\nreturn outOfDateNote;`)() as OutOfDateNote;
}

const OUT_OF_DATE = `⚠ claude-code: ${OUT_OF_DATE_TEXT}, plugin installed (run \`${UPDATE_COMMAND}\` to update)`;
const CURRENT = '✓ claude-code: present, plugin installed';

describe.each(Object.entries(COPIES))('the out-of-date note in the %s', (_name, file) => {
  const note = noteFunctionIn(file);

  it('adds a one-line note that names the update command when the installed copy is out of date', () => {
    const text = note(`${CURRENT.replace('claude-code', 'codex')}\n${OUT_OF_DATE}\n`, 'claude-code');

    expect(text).not.toBeNull();
    expect(text).not.toContain('\n');
    expect(text).toContain(`\`${UPDATE_COMMAND}\``);
  });

  it('says nothing when the installed copy matches the shipped one', () => {
    expect(note(`${CURRENT}\n`, 'claude-code')).toBeNull();
  });

  it('says nothing when the harness has no installed copy', () => {
    expect(note('✓ codex: present\n', 'claude-code')).toBeNull();
    expect(note('', 'claude-code')).toBeNull();
  });

  it('reads only its own harness\'s line', () => {
    expect(note(`${OUT_OF_DATE}\n✓ codex: present\n`, 'codex')).toBeNull();
    expect(note(`✓ claude-code: present\n⚠ codex: ${OUT_OF_DATE_TEXT} (run \`${UPDATE_COMMAND}\` to update)\n`, 'codex')).not.toBeNull();
  });

  it('only names the command and never runs it', () => {
    expect(note(`${OUT_OF_DATE}\n`, 'claude-code')).toMatch(/Run `nodespace skill install` to update it/);
  });
});

it('holds the same note in both copies', () => {
  const outputs = Object.values(COPIES).map(file => noteFunctionIn(file)(`${OUT_OF_DATE}\n`, 'claude-code'));

  expect(outputs[0]).toBe(outputs[1]);
});
