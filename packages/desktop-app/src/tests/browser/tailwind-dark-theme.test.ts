/**
 * Tailwind `dark:` utilities follow the app's theme class, not the OS setting.
 *
 * `tailwind.config.js` sets `darkMode: 'class'`, so a `dark:` utility compiles
 * to a `.dark` descendant selector. Without it Tailwind keys the utilities to
 * `@media (prefers-color-scheme: dark)` and an OS in dark mode restyles an app
 * set to light. The browser tier cannot flip the OS colour scheme on every
 * engine, so the OS half is asserted on the compiled stylesheet (no
 * `prefers-color-scheme` rule exists for a utility to hide behind) and the app
 * half on the computed style of a warning alert in each theme.
 */
import { describe, it, expect, beforeAll, afterEach } from 'vitest';
import appCss from '../../app.css?inline';
import { alertVariants } from '$lib/components/ui/alert/types';

let appStyle: HTMLStyleElement;

function compiledRules(): string[] {
  return [...(appStyle.sheet?.cssRules ?? [])].map((rule) => rule.cssText);
}

function backgroundOf(theme: 'light' | 'dark'): string {
  document.documentElement.classList.remove('light', 'dark');
  document.documentElement.classList.add(theme);
  const el = document.createElement('div');
  el.className = alertVariants({ variant: 'warning' });
  document.body.appendChild(el);
  return getComputedStyle(el).backgroundColor;
}

describe('Tailwind dark utilities follow the app theme', () => {
  beforeAll(() => {
    appStyle = document.createElement('style');
    appStyle.textContent = appCss;
    document.head.appendChild(appStyle);
  });

  afterEach(() => {
    document.documentElement.classList.remove('light', 'dark');
    document.body.replaceChildren();
  });

  it('keys no utility to the OS colour scheme', () => {
    const osKeyed = compiledRules().filter((css) => css.includes('prefers-color-scheme'));
    expect(osKeyed).toEqual([]);
  });

  it('applies a dark: utility only under the dark class', () => {
    const light = backgroundOf('light');
    document.body.replaceChildren();
    const dark = backgroundOf('dark');
    expect(dark).not.toBe(light);
    // yellow-50 over a light theme, yellow-950 at 30% over a dark one.
    expect(light).toBe('rgb(254, 252, 232)');
    expect(dark).toMatch(/^rgba?\(.*\)$/);
  });
});
