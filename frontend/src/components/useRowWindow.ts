import React, { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from 'react';

/**
 * Windowing for a list of fixed-height rows in a scroll container, where one row may carry an
 * extra block of known height below it (an inline expanded commit). Only rows in view (plus
 * `overscan` on each side) are rendered; `padTop` / `padBottom` stand in for the rest, so the
 * scrollbar and "load more near the end" checks see the full height.
 */
export function useRowWindow(opts: {
  scrollRef: RefObject<HTMLElement | null>;
  count: number;
  rowH: number;
  /** Space above the first row inside the scroller (a sticky header, padding). */
  offsetTop?: number;
  overscan?: number;
  /** A row followed by an extra block of this height. */
  extra?: { index: number; height: number } | null;
}) {
  const { scrollRef, count, rowH, offsetTop = 0, overscan = 12 } = opts;
  const extraIdx = opts.extra && opts.extra.index >= 0 && opts.extra.index < count ? opts.extra.index : -1;
  const extraH = extraIdx >= 0 ? (opts.extra?.height ?? 0) : 0;

  /** Top of row `i` in content coordinates (rows start at 0). */
  const rowTop = useCallback(
    (i: number) => i * rowH + (extraIdx >= 0 && i > extraIdx ? extraH : 0),
    [rowH, extraIdx, extraH]
  );
  const indexAt = useCallback(
    (y: number) => {
      if (extraIdx >= 0) {
        const extraStart = (extraIdx + 1) * rowH;
        if (y >= extraStart + extraH) y -= extraH;
        else if (y >= extraStart) y = extraStart - 1; // inside the extra block: its own row
      }
      return Math.max(0, Math.floor(y / rowH));
    },
    [rowH, extraIdx, extraH]
  );

  const [range, setRange] = useState({ start: 0, end: Math.min(count, 60) });
  const recompute = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const top = el.scrollTop - offsetTop;
    const start = Math.max(0, indexAt(top) - overscan);
    const end = Math.min(count, indexAt(top + el.clientHeight) + 1 + overscan);
    setRange((p) => (p.start === start && p.end === end ? p : { start, end }));
  }, [scrollRef, offsetTop, indexAt, overscan, count]);

  // The scroller can mount after this hook (a collapsed section opened), so check it on every
  // render and (re)attach the listeners when it changes. `recompute` only sets state on change.
  const recomputeRef = useRef(recompute);
  recomputeRef.current = recompute;
  const attached = useRef<{ el: HTMLElement; off: () => void } | null>(null);
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (attached.current?.el !== el) {
      attached.current?.off();
      attached.current = null;
      if (el) {
        const on = () => recomputeRef.current();
        el.addEventListener('scroll', on, { passive: true });
        const ro = new ResizeObserver(on);
        ro.observe(el);
        attached.current = {
          el,
          off: () => {
            el.removeEventListener('scroll', on);
            ro.disconnect();
          },
        };
      }
    }
    recompute();
  });
  useEffect(
    () => () => {
      attached.current?.off();
      attached.current = null; // StrictMode re-runs effects: let the next run attach again
    },
    []
  );

  const total = count * rowH + extraH;
  const start = Math.min(range.start, count);
  const end = Math.min(Math.max(range.end, start), count);

  /** Scrolls row `i` into view (rendered or not). */
  const scrollToIndex = useCallback(
    (i: number, block: 'center' | 'nearest' = 'nearest', behavior: ScrollBehavior = 'auto') => {
      const el = scrollRef.current;
      if (!el || i < 0 || i >= count) return;
      const top = offsetTop + rowTop(i);
      let to: number | null;
      if (block === 'center') to = top - (el.clientHeight - rowH) / 2;
      else if (top < el.scrollTop + offsetTop) to = top - offsetTop;
      else if (top + rowH > el.scrollTop + el.clientHeight) to = top + rowH - el.clientHeight;
      else to = null;
      if (to !== null) el.scrollTo({ top: Math.max(0, to), behavior });
    },
    [scrollRef, count, offsetTop, rowTop, rowH]
  );

  return {
    start,
    end,
    padTop: rowTop(start),
    // `rowTop(end)` already counts the extra block when it is rendered or above the window.
    padBottom: Math.max(0, total - rowTop(end)),
    scrollToIndex,
  };
}

/**
 * Height of an element, kept current with a ResizeObserver. The last height is kept while the
 * element is unmounted (scrolled out of a window), so the space it takes stays reserved.
 */
export function useElementHeight<T extends HTMLElement>(): [(el: T | null) => void, number] {
  const [el, setEl] = useState<T | null>(null);
  const [h, setH] = useState(0);
  useEffect(() => {
    if (!el) return;
    const ro = new ResizeObserver(() => setH(el.getBoundingClientRect().height));
    ro.observe(el);
    setH(el.getBoundingClientRect().height);
    return () => ro.disconnect();
  }, [el]);
  return [setEl, h];
}

/**
 * For a pane that stays mounted (keeping its state) but renders nothing while inactive: remembers
 * the scroll position of its list and puts it back when the pane is shown again. Pass the
 * returned handler as the list's `onScroll`.
 */
export function useKeptScroll(active: boolean, scrollRef: RefObject<HTMLElement | null>) {
  const top = useRef(0);
  useLayoutEffect(() => {
    if (active && scrollRef.current) scrollRef.current.scrollTop = top.current;
  }, [active, scrollRef]);
  return useCallback((e: React.UIEvent<HTMLElement>) => {
    top.current = e.currentTarget.scrollTop;
  }, []);
}
