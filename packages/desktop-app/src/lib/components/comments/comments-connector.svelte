<!--
  CommentsConnector - joins the node the Comments panel is open on to its comments.

  The node and its descendants sit in a bracket: a line on the top, the left and the
  bottom, open on the right. The bracket's top and bottom lines go on as two straight,
  angled lines across the panel's border to the top and bottom of that node's comments,
  and along their edges to the panel's far side; a node with no comments is joined to
  the composer, where its first comment is written. The root node has no bracket: the
  whole viewer is its.

  Everything here is drawn from the layout the browser already has, so the drawing is
  pushed straight to the DOM on every scroll, resize and change below the viewer; none
  of it is reactive state. Opening a node from its count scrolls the panel so its
  comments line up with it.
-->

<script lang="ts">
  let {
    host,
    nodeArea,
    rowIds,
    targetId,
    align
  }: {
    /** The viewer element both the node area and the panel are in. */
    host: HTMLElement;
    /** The scrolling area the node rows are in; the bracket scrolls with them. */
    nodeArea: HTMLElement;
    /** The open node's row and its descendants' rows, in order; empty for the root. */
    rowIds: readonly string[];
    targetId: string;
    /** Line the panel's comments up with the node once, as the panel opens on it. */
    align: boolean;
  } = $props();

  // The node the panel was last lined up with: plain, not state, so lining up happens
  // once per node opened and not again when its rows change.
  let alignedTarget: string | null = null;

  let svg: SVGSVGElement | undefined;
  let topLine: SVGPathElement | undefined;
  let bottomLine: SVGPathElement | undefined;

  const firstRowId = $derived(rowIds[0] ?? null);
  const lastRowId = $derived(rowIds.at(-1) ?? null);

  function rowOf(id: string): HTMLElement | null {
    const node = nodeArea.querySelector<HTMLElement>(`[data-node-id="${CSS.escape(id)}"]`);
    return node?.closest<HTMLElement>('.node-container') ?? null;
  }

  /**
   * Where the bracket goes, in the node area's content coordinates: around the rows,
   * ending at their right edge, so the area's padding beyond it is the gutter the
   * connector lines cross at an angle.
   */
  function bracketBox(first: HTMLElement, last: HTMLElement) {
    const area = nodeArea.getBoundingClientRect();
    const firstBox = first.getBoundingClientRect();
    const top = firstBox.top - area.top + nodeArea.scrollTop;
    const bottom = last.getBoundingClientRect().bottom - area.top + nodeArea.scrollTop;
    return { top, bottom, left: firstBox.left - area.left, right: firstBox.right - area.left };
  }

  /** The element the lines end on: the node's comments, or the composer when it has none. */
  function endOf(): { box: DOMRect; edge: DOMRect } | null {
    const panel = host.querySelector<HTMLElement>('[data-comments-panel]');
    if (!panel) return null;
    const group = panel.querySelector<HTMLElement>(`[data-comment-group="${CSS.escape(targetId)}"]`);
    if (group) {
      const list = panel.querySelector<HTMLElement>('[data-comments-list]');
      return { box: group.getBoundingClientRect(), edge: (list ?? panel).getBoundingClientRect() };
    }
    const composer = panel.querySelector<HTMLElement>('[data-comments-composer]');
    if (!composer) return null;
    return { box: composer.getBoundingClientRect(), edge: panel.getBoundingClientRect() };
  }

  $effect(() => {
    // Effect: draws the bracket and its lines into the DOM and keeps them drawn as the
    // node area and the panel scroll, resize and change. Reads only props; writes no state.
    const first = firstRowId;
    const last = lastRowId;
    const target = targetId;
    const shouldAlign = align;
    if (!svg || !topLine || !bottomLine) return;
    const lines = [topLine, bottomLine] as const;

    const bracket = document.createElement('div');
    bracket.className = 'comments-bracket';
    bracket.setAttribute('aria-hidden', 'true');
    nodeArea.appendChild(bracket);

    // Line the node's comments up with it as the panel opens on it, once they are shown.
    if (!shouldAlign) alignedTarget = target;
    function lineUp(firstRow: HTMLElement) {
      if (alignedTarget === target) return;
      const group = host.querySelector<HTMLElement>(
        `[data-comment-group="${CSS.escape(target)}"]`
      );
      const list = host.querySelector<HTMLElement>('[data-comments-list]');
      if (!group || !list) return;
      alignedTarget = target;
      list.scrollTop += group.getBoundingClientRect().top - firstRow.getBoundingClientRect().top;
    }

    function draw() {
      const firstRow = first ? rowOf(first) : null;
      const lastRow = last ? rowOf(last) : null;
      if (firstRow) lineUp(firstRow);
      const end = endOf();
      if (!firstRow || !lastRow) {
        bracket.style.display = 'none';
        for (const line of lines) line.removeAttribute('d');
        return;
      }
      const box = bracketBox(firstRow, lastRow);
      bracket.style.display = '';
      bracket.style.top = `${box.top}px`;
      bracket.style.left = `${box.left}px`;
      bracket.style.width = `${box.right - box.left}px`;
      bracket.style.height = `${box.bottom - box.top}px`;

      const b = bracket.getBoundingClientRect();
      const area = nodeArea.getBoundingClientRect();
      const viewer = host.getBoundingClientRect();
      // A pane too narrow for the panel beside the nodes has nothing to join.
      if (!end || end.edge.left <= b.right) {
        for (const line of lines) line.removeAttribute('d');
        return;
      }
      const clamp = (y: number, r: DOMRect) => Math.min(Math.max(y, r.top), r.bottom) - viewer.top;
      const x0 = b.right - viewer.left;
      const x2 = end.edge.left - viewer.left;
      const x3 = end.edge.right - viewer.left;
      const path = (yNode: number, yComments: number) => `M${x0} ${yNode}L${x2} ${yComments}H${x3}`;
      topLine!.setAttribute('d', path(clamp(b.top + 0.5, area), clamp(end.box.top + 0.5, end.edge)));
      bottomLine!.setAttribute(
        'd',
        path(clamp(b.bottom - 0.5, area), clamp(end.box.bottom - 0.5, end.edge))
      );
    }

    let frame: number | null = null;
    const schedule = () => {
      if (frame !== null) return;
      frame = requestAnimationFrame(() => {
        frame = null;
        draw();
      });
    };
    draw();

    host.addEventListener('scroll', schedule, { capture: true, passive: true });
    const resizes = new ResizeObserver(schedule);
    resizes.observe(host);
    const changes = new MutationObserver(schedule);
    changes.observe(host, { childList: true, subtree: true, characterData: true });

    return () => {
      if (frame !== null) cancelAnimationFrame(frame);
      host.removeEventListener('scroll', schedule, { capture: true });
      resizes.disconnect();
      changes.disconnect();
      bracket.remove();
      for (const line of lines) line.removeAttribute('d');
    };
  });
</script>

<svg class="comments-connector" bind:this={svg} aria-hidden="true">
  <path bind:this={topLine} />
  <path bind:this={bottomLine} />
</svg>

<style>
  .comments-connector {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    pointer-events: none;
    z-index: 3;
    fill: none;
    stroke: hsl(var(--border));
    stroke-width: 1;
  }

  /* Appended into the node area by the effect above, so it is styled globally. */
  :global(.comments-bracket) {
    position: absolute;
    pointer-events: none;
    border: 1px solid hsl(var(--border));
    border-right: 0;
    border-radius: 0.25rem 0 0 0.25rem;
  }
</style>
