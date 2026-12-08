/**
 * TabSystem — the line under the tab bar runs edge to edge.
 *
 * The line is drawn by three things: each inactive tab's bottom border, the end
 * drop zone after the last tab, and the bar's `::after` filler to its right. The
 * active tab draws none, so it stays open to the page below. Whether those spans
 * meet is a layout question, and Happy-DOM computes no layout, so this needs a
 * real browser.
 *
 * The app's theme tokens come from `app.css`, which this tier does not load, so
 * the host sets the tokens the tab bar reads, once with the light values and
 * once with the dark ones.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import { flushSync } from 'svelte';
import { mockTauriCore } from '../helpers/mock-tauri-core';

vi.mock('@tauri-apps/api/core', () => mockTauriCore());

import TabSystem from '$lib/components/layout/tab-system.svelte';
import {
  navigationStore,
  addTab,
  resetTabState,
  getOrderedTabsForPane,
  DEFAULT_PANE_ID,
  type Tab,
  type Pane
} from '$lib/stores/navigation.svelte';

const THEMES = {
  light: {
    '--border': '240 6% 90%',
    '--tab-bar-background': '240 5% 92%',
    '--inactive-tab-background': '240 5% 88%',
    '--active-tab-background': '0 0% 100%',
    '--primary': '174 67% 35%'
  },
  dark: {
    '--border': '0 0% 100% / .1',
    '--tab-bar-background': '240 4% 14%',
    '--inactive-tab-background': '240 4% 17%',
    '--active-tab-background': '0 0% 9%',
    '--primary': '173 50% 41%'
  }
} as const;

type Theme = keyof typeof THEMES;

function makeTabs(paneId: string, prefix: string): Tab[] {
  return ['One', 'Two', 'Three'].map((title, i) => ({
    id: `${prefix}-${i}`,
    title,
    type: 'placeholder',
    closeable: true,
    paneId
  }));
}

function makeHost(theme: Theme, width: number, parent: HTMLElement = document.body): HTMLElement {
  const host = document.createElement('div');
  host.style.width = `${width}px`;
  for (const [name, value] of Object.entries(THEMES[theme])) {
    host.style.setProperty(name, value);
  }
  parent.appendChild(host);
  return host;
}

function renderPane(host: HTMLElement, pane: Pane, tabs: Tab[], activeTabId: string): HTMLElement {
  render(TabSystem, { target: host, props: { tabs, activeTabId, pane } });
  const bar = host.querySelector<HTMLElement>('.tab-bar');
  if (!bar) throw new Error('No tab bar rendered');
  return bar;
}

function hasBottomLine(el: Element, pseudo?: string): boolean {
  const style = getComputedStyle(el, pseudo);
  return style.borderBottomStyle === 'solid' && parseFloat(style.borderBottomWidth) >= 1;
}

/**
 * The horizontal spans of the bar's width that carry no bottom line, rounded to
 * whole pixels. The `::after` filler has no rect of its own: it fills from the
 * last child's right edge to the bar's right edge.
 */
function gapsInBottomLine(bar: HTMLElement): Array<[number, number]> {
  const barRect = bar.getBoundingClientRect();
  const covered: Array<[number, number]> = [];
  const children = Array.from(bar.children);
  for (const child of children) {
    if (hasBottomLine(child)) {
      const r = child.getBoundingClientRect();
      covered.push([r.left, r.right]);
    }
  }
  const last = children[children.length - 1];
  if (hasBottomLine(bar, '::after')) {
    covered.push([last.getBoundingClientRect().right, barRect.right]);
  }

  covered.sort((a, b) => a[0] - b[0]);
  const gaps: Array<[number, number]> = [];
  let reached = barRect.left;
  for (const [left, right] of covered) {
    if (left - reached >= 1) gaps.push([Math.round(reached), Math.round(left)]);
    reached = Math.max(reached, right);
  }
  if (barRect.right - reached >= 1) gaps.push([Math.round(reached), Math.round(barRect.right)]);
  return gaps;
}

/**
 * How far, in CSS pixels, the line's farthest segment sits from the bar's
 * bottom edge. Unrounded: on a 2x display a half-pixel offset is a visible step
 * in the line even when no span is missing.
 */
function lineOffset(bar: HTMLElement): number {
  const bottom = bar.getBoundingClientRect().bottom;
  let offset = 0;
  for (const child of Array.from(bar.children)) {
    if (hasBottomLine(child)) {
      offset = Math.max(offset, Math.abs(child.getBoundingClientRect().bottom - bottom));
    }
  }
  return offset;
}

function tabSpan(bar: HTMLElement, index: number): Array<[number, number]> {
  const r = bar.querySelectorAll('.tab-item')[index].getBoundingClientRect();
  return [[Math.round(r.left), Math.round(r.right)]];
}

describe('TabSystem bottom line', () => {
  beforeEach(() => {
    resetTabState();
  });

  afterEach(() => {
    cleanup();
    document.body.innerHTML = '';
  });

  for (const theme of Object.keys(THEMES) as Theme[]) {
    it(`is broken only under the active tab when the last tab is active (${theme})`, () => {
      const pane: Pane = { id: 'pane-a', width: 100, tabIds: [] };
      const tabs = makeTabs(pane.id, 'a');
      const bar = renderPane(makeHost(theme, 600), pane, tabs, tabs[2].id);

      expect(gapsInBottomLine(bar)).toEqual(tabSpan(bar, 2));
      expect(lineOffset(bar)).toBeLessThan(0.25);
    });

    it(`is broken only under the active tab when the last tab is inactive (${theme})`, () => {
      const pane: Pane = { id: 'pane-a', width: 100, tabIds: [] };
      const tabs = makeTabs(pane.id, 'a');
      const bar = renderPane(makeHost(theme, 600), pane, tabs, tabs[0].id);

      expect(gapsInBottomLine(bar)).toEqual(tabSpan(bar, 0));
      expect(lineOffset(bar)).toBeLessThan(0.25);
    });
  }

  it('gives the last tab a right border and no other tab one', () => {
    const pane: Pane = { id: 'pane-a', width: 100, tabIds: [] };
    const tabs = makeTabs(pane.id, 'a');
    const bar = renderPane(makeHost('light', 600), pane, tabs, tabs[0].id);

    const rightBorders = Array.from(bar.querySelectorAll('.tab-item')).map((tab) =>
      parseFloat(getComputedStyle(tab).borderRightWidth)
    );
    expect(rightBorders).toEqual([0, 0, 1]);
  });

  it('is broken only under the active tab in each pane of a split view', () => {
    const split = document.createElement('div');
    split.style.display = 'flex';
    document.body.appendChild(split);

    const left: Pane = { id: 'pane-left', width: 50, tabIds: [] };
    const right: Pane = { id: 'pane-right', width: 50, tabIds: [] };
    const leftTabs = makeTabs(left.id, 'l');
    const rightTabs = makeTabs(right.id, 'r');
    const leftBar = renderPane(makeHost('light', 450, split), left, leftTabs, leftTabs[1].id);
    const rightBar = renderPane(makeHost('light', 450, split), right, rightTabs, rightTabs[2].id);

    expect(gapsInBottomLine(leftBar)).toEqual(tabSpan(leftBar, 1));
    expect(gapsInBottomLine(rightBar)).toEqual(tabSpan(rightBar, 2));
    expect(lineOffset(leftBar)).toBeLessThan(0.25);
    expect(lineOffset(rightBar)).toBeLessThan(0.25);
  });

  it('shows the drop indicator on the end zone and moves a dropped tab to the end', () => {
    const tabs = makeTabs(DEFAULT_PANE_ID, 'd');
    for (const tab of tabs) addTab(tab, false);
    const pane = navigationStore.state.panes.find((p) => p.id === DEFAULT_PANE_ID);
    if (!pane) throw new Error('No default pane');
    const paneTabs = getOrderedTabsForPane(navigationStore.state, DEFAULT_PANE_ID);
    const bar = renderPane(makeHost('light', 900), pane, paneTabs, paneTabs[0].id);

    const source = bar.querySelector<HTMLElement>(`.tab-item[title="One"]`);
    const endZone = bar.querySelector<HTMLElement>('.tab-end-drop-zone');
    if (!source || !endZone) throw new Error('Tab or end zone missing');

    const dataTransfer = new DataTransfer();
    source.dispatchEvent(new DragEvent('dragstart', { bubbles: true, cancelable: true, dataTransfer }));
    endZone.dispatchEvent(new DragEvent('dragenter', { bubbles: true, cancelable: true, dataTransfer }));
    endZone.dispatchEvent(new DragEvent('dragover', { bubbles: true, cancelable: true, dataTransfer }));
    flushSync();

    expect(endZone.classList.contains('tab-end-drop-zone--active')).toBe(true);
    expect(parseFloat(getComputedStyle(endZone).borderLeftWidth)).toBe(3);
    expect(getComputedStyle(endZone, '::before').content).not.toBe('none');
    expect(gapsInBottomLine(bar)).toEqual(tabSpan(bar, 0));
    expect(lineOffset(bar)).toBeLessThan(0.25);

    endZone.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer }));
    source.dispatchEvent(new DragEvent('dragend', { bubbles: true, cancelable: true, dataTransfer }));
    flushSync();

    const order = getOrderedTabsForPane(navigationStore.state, DEFAULT_PANE_ID).map((t) => t.title);
    expect(order.slice(-1)).toEqual(['One']);
    expect(endZone.classList.contains('tab-end-drop-zone--active')).toBe(false);
  });
});
