/**
 * Every `aria-invalid:` class in the UI kit must compile to a CSS rule.
 *
 * Tailwind 3.4 has no built-in `aria-invalid` variant, so without the
 * `theme.aria.invalid` entry in tailwind.config.js these classes generated
 * nothing and an invalid field showed no red border or ring. Happy-DOM applies
 * no Tailwind, so this runs the real Tailwind compiler over the UI kit sources.
 */

import { describe, it, expect } from 'vitest';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import postcss from 'postcss';
import tailwindcss from 'tailwindcss';
import tailwindConfig from '../../../tailwind.config.js';

const packageRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..');
const uiDir = path.join(packageRoot, 'src/lib/components/ui');

function sourceFiles(dir: string): string[] {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const full = path.join(dir, e.name);
    if (e.isDirectory()) return sourceFiles(full);
    return /\.(svelte|ts|js)$/.test(e.name) && !/\.test\./.test(e.name) ? [full] : [];
  });
}

const files = sourceFiles(uiDir);
const classes = [
  ...new Set(
    files.flatMap(
      (f) => fs.readFileSync(f, 'utf8').match(/(?:dark:)?aria-invalid:[^\s'"`]+/g) ?? []
    )
  )
];

async function compile(content: string): Promise<postcss.Root> {
  const result = await postcss([
    tailwindcss({ ...tailwindConfig, content: [{ raw: content }] })
  ]).process('@tailwind utilities;', { from: undefined });
  return result.root;
}

const escape = (c: string) => c.replace(/[:/]/g, (ch) => `\\${ch}`);

describe('aria-invalid classes in the UI kit', () => {
  it('finds the UI kit aria-invalid classes', () => {
    expect(classes).toEqual(
      expect.arrayContaining([
        'aria-invalid:border-destructive',
        'aria-invalid:ring-destructive/20',
        'dark:aria-invalid:ring-destructive/40'
      ])
    );
  });

  it('every aria-invalid class compiles to a rule on [aria-invalid="true"]', async () => {
    const root = await compile(classes.join(' '));
    const missing = classes.filter((cls) => {
      let found = false;
      root.walkRules((rule) => {
        if (
          rule.selector.includes(`.${escape(cls)}`) &&
          rule.selector.includes('[aria-invalid="true"]')
        ) {
          found = true;
        }
      });
      return !found;
    });
    expect(missing).toEqual([]);
  });

  it('sets the destructive border and ring in light, and a ring under .dark', async () => {
    const root = await compile(classes.join(' '));
    const decls = (selectorPart: string) => {
      const out: string[] = [];
      root.walkRules((rule) => {
        if (rule.selector.includes(selectorPart))
          rule.walkDecls((d) => {
            out.push(`${d.prop}: ${d.value}`);
          });
      });
      return out.join(';');
    };
    expect(decls(`.${escape('aria-invalid:border-destructive')}[aria-invalid="true"]`)).toContain(
      'var(--destructive)'
    );
    const light = decls(`.${escape('aria-invalid:ring-destructive/20')}[aria-invalid="true"]`);
    expect(light).toContain('--tw-ring-color');
    expect(light).toContain('var(--destructive)');
    const dark = decls(
      `.${escape('dark:aria-invalid:ring-destructive/40')}[aria-invalid="true"]:is(.dark *)`
    );
    expect(dark).toContain('--tw-ring-color');
    expect(dark).toContain('var(--destructive)');
  });

  it.each([
    'busy',
    'checked',
    'disabled',
    'expanded',
    'hidden',
    'pressed',
    'readonly',
    'required',
    'selected'
  ])('keeps the built-in aria-%s variant', async (name) => {
    const cls = `aria-${name}:opacity-50`;
    const root = await compile(cls);
    let found = false;
    root.walkRules((rule) => {
      if (rule.selector.includes(`.${escape(cls)}[aria-${name}="true"]`)) found = true;
    });
    expect(found).toBe(true);
  });

  it('keeps the button base aria-disabled classes compiling', async () => {
    const root = await compile('aria-disabled:pointer-events-none aria-disabled:opacity-50');
    const sel: string[] = [];
    root.walkRules((r) => {
      sel.push(r.selector);
    });
    expect(sel).toHaveLength(2);
    expect(sel.every((s) => s.includes('[aria-disabled="true"]'))).toBe(true);
  });
});
