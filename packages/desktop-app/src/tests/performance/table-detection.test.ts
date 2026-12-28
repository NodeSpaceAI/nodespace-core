/**
 * Table detection runs on every keystroke, so a very long single line must not make it slow
 * (no backtracking blow-up). Timing assertions live in the performance tier, which is not
 * part of the merge gate.
 */
import { describe, it, expect } from 'vitest';
import { pluginRegistry } from '$lib/plugins/plugin-registry';

describe('table detection performance', () => {
  it('stays fast on a very long single line', () => {
    const start = performance.now();
    for (const line of ['a'.repeat(200_000), 'a|'.repeat(100_000), '|'.repeat(200_000)]) {
      pluginRegistry.detectPatternInContent(line);
      pluginRegistry.detectPatternInContent(line + '\n---');
    }
    expect(performance.now() - start).toBeLessThan(1000);
  });
});
