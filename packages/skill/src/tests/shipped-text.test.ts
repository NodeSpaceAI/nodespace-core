import { beforeAll, describe, it, expect } from 'vitest';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { CONSENT_RULES, ORIENTATION } from '../shipped-text.js';
import { AGENTS, SHARED_PLUGIN_DIR } from '../agents.js';

const PACKAGE_ROOT = join(import.meta.dirname, '../..');

/**
 * The value of `const <name> = [ ...string literals ].join('\n')` in a
 * plugin's source. A plugin is installed as files of its own, so it holds the
 * text as a literal and cannot be imported here for it.
 */
function constantIn(source: string, name: string): string | undefined {
  const literal = new RegExp(`const ${name} = (\\[\\n(?:\\s+(?:'(?:[^'\\\\]|\\\\.)*'|"(?:[^"\\\\]|\\\\.)*"),\\n)+\\])\\.join\\('\\\\n'\\)`).exec(source)?.[1];
  if (literal === undefined) return undefined;
  return (new Function(`return ${literal}`)() as string[]).join('\n');
}

/**
 * The file each plugin keeps its copy in: the Claude Code plugin's hooks
 * module, and the module the Codex hooks, the Pi extension and the OpenCode plugin all install.
 */
const COPIES: Record<string, string> = {
  'claude-code': 'plugins/claude-code/hooks/register.ts',
  codex: `${SHARED_PLUGIN_DIR}/nodespace-session.ts`,
  antigravity: `${SHARED_PLUGIN_DIR}/nodespace-session.ts`,
  pi: `${SHARED_PLUGIN_DIR}/nodespace-session.ts`,
  opencode: `${SHARED_PLUGIN_DIR}/nodespace-session.ts`,
};

describe('the text shipped to every agent', () => {
  // One wording, whichever harness an agent runs in (ADR-093 §5, §7). A copy
  // edited alone would give one harness's agents different confirmation rules.
  it.each(Object.entries(COPIES))('is the same in the %s plugin as in the one source', (_name, file) => {
    const source = readFileSync(join(PACKAGE_ROOT, file), 'utf8');

    expect(constantIn(source, 'ORIENTATION'), `${file} holds no ORIENTATION literal`).toBe(ORIENTATION);
    expect(constantIn(source, 'CONSENT_RULES'), `${file} holds no CONSENT_RULES literal`).toBe(CONSENT_RULES);
  });

  it('checks a copy for every harness that has a plugin, in a file that plugin installs', () => {
    const withPlugin = AGENTS.filter(agent => agent.plugin).map(agent => agent.name);
    expect(Object.keys(COPIES).sort()).toEqual([...withPlugin].sort());

    for (const agent of AGENTS) {
      const plugin = agent.plugin;
      if (!plugin) continue;
      const installed = [
        ...plugin.files.map(file => `${plugin.dir}/${file}`),
        ...(plugin.shared ?? []).map(([file]) => `${SHARED_PLUGIN_DIR}/${file}`),
      ];
      expect(installed, `${agent.name} does not install ${COPIES[agent.name]}`).toContain(COPIES[agent.name]);
    }
  });

  it('reads a literal out of a source file as its value', () => {
    const source = "const SAMPLE = [\n  'a `b`',\n  \"it's\",\n].join('\\n')\n";
    expect(constantIn(source, 'SAMPLE')).toBe("a `b`\nit's");
    expect(constantIn(source, 'OTHER')).toBeUndefined();
  });
});

describe('the context the daemon gives an ACP session', () => {
  // The harness plugin's hooks do not run under an ACP agent, so the daemon
  // appends the same shipped text to the session's system prompt.
  const source = readFileSync(join(PACKAGE_ROOT, '../agent/src/acp/context.rs'), 'utf8');
  const rustConstant = (name: string) =>
    new RegExp(`pub const ${name}: &str = r##"([\\s\\S]*?)"##;`).exec(source)?.[1];

  it('holds the orientation word for word', () => {
    expect(rustConstant('ORIENTATION')).toBe(ORIENTATION);
  });

  it('holds the confirmation rules word for word', () => {
    expect(rustConstant('CONSENT_RULES')).toBe(CONSENT_RULES);
  });
});

describe('the instructions the MCP server sends on connect', () => {
  // A desktop chat reaches NodeSpace through the passthrough tool alone, and
  // these instructions are all it is told. They carry the plugins'
  // confirmation rules and playbook, speak of the tool instead of the
  // command, and hold no skill list, since they are resident in every
  // conversation of that client.
  const source = readFileSync(join(PACKAGE_ROOT, '../cli/src/commands/mcp.rs'), 'utf8');
  const instructions = /pub const INSTRUCTIONS: &str = r##"([\s\S]*?)"##;/.exec(source)?.[1] ?? '';

  // Every case below would pass on nothing, so nothing fails them all.
  beforeAll(() => {
    expect(instructions, 'mcp.rs holds no INSTRUCTIONS raw string').not.toBe('');
  });

  it('holds the confirmation rules word for word', () => {
    expect(instructions).toContain(CONSENT_RULES);
  });

  it("explains the playbook in the orientation's words", () => {
    const playbook = /The workspace runs a playbook[^.]*\./.exec(ORIENTATION)?.[0];
    expect(playbook).toBeDefined();
    expect(instructions).toContain(playbook);
  });

  it('says to list the skills first, and lists none itself', () => {
    expect(instructions).toContain('`skill list`');
    const bullets = (text: string) => text.split('\n').filter(line => line.startsWith('- '));
    expect(bullets(instructions)).toEqual(bullets(CONSENT_RULES));
  });

  it('names no workflow', () => {
    expect(instructions).not.toMatch(/\b(ADRs?|designs|plans|specs?|issues?)\b/);
  });
});

describe('SKILL.md and the orientation explain the playbook without describing one', () => {
  const skill = readFileSync(join(PACKAGE_ROOT, 'SKILL.md'), 'utf8');
  const parts = ['schemas', 'skills', 'Plays', 'saved queries'];

  it('names the four parts of a playbook, here and in the orientation', () => {
    for (const part of parts) {
      expect(skill.toLowerCase(), `SKILL.md omits ${part}`).toContain(part.toLowerCase());
      expect(ORIENTATION, `the orientation omits ${part}`).toContain(part);
    }
    expect(skill).toContain('A workspace may change it, replace it or add its own');
  });

  it('names no record of one workflow as something to write', () => {
    for (const text of [skill, ORIENTATION]) {
      expect(text).not.toMatch(/\b(ADRs?|designs|plans)\b/);
      expect(text).not.toMatch(/\b(write|author|record|create) (a|an|the) (spec|decision|issue)\b/i);
    }
  });

  it('never calls a fetched skill guidance, and puts the fetch rule straight after the version check', () => {
    expect(skill).not.toMatch(/guidance/i);
    const check = skill.indexOf('## First: Check the CLI Version');
    const fetch = skill.indexOf('## Then: List the Skills and Fetch the One for Each Step');
    expect(check).toBeGreaterThanOrEqual(0);
    expect(skill.slice(check + 1).indexOf('\n## ') + check + 1).toBe(fetch - 1);
  });

  it('tells terminals that render markdown to use the markdown link form, not the bare-URL fallback', () => {
    expect(skill).toContain('A terminal that renders markdown');
    expect(skill).toContain('uses the link form');
  });
});
