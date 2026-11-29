import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Search } from 'lucide-react';
import { rawUrl } from '../utils/media';
import { makeFormatter } from './sheet/format';
import { SheetStore } from './sheet/store';
import { K_ERR, K_NUM, type RowChunk, type SheetInfo, type WorkerIn, type WorkerOut } from './sheet/types';

/*
 * Spreadsheet viewer. The worker streams cells in; this file only draws what is on screen: the
 * non-empty cells of the visible rows/columns (empty cells cost nothing; gridlines are CSS), with
 * sticky headers, Excel-style text overflow, merged cells, selection, find, copy and live stats.
 */

const ROW_H = 22;
const HEAD_H = 22;
const MAX_ROWS = 1_048_576;
const MAX_COLS = 16_384;
const charPx = (w: number) => Math.round(w * 7 + 5); // Excel width (chars of the max digit) → px

export function colName(c: number): string {
  let s = '';
  for (let n = c + 1; n > 0; n = Math.floor((n - 1) / 26)) s = String.fromCharCode(65 + ((n - 1) % 26)) + s;
  return s;
}

const newWorker = () => new Worker(new URL('./sheet/sheetWorker.ts', import.meta.url), { type: 'module' });

interface Sel {
  r: number;
  c: number;
  r2: number;
  c2: number;
}
const norm = (s: Sel) => ({
  r1: Math.min(s.r, s.r2),
  c1: Math.min(s.c, s.c2),
  r2: Math.max(s.r, s.r2),
  c2: Math.max(s.c, s.c2),
});

/** Largest i with a[i] <= x. */
function floorIdx(a: Float64Array, x: number): number {
  let lo = 0;
  let hi = a.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (a[mid] <= x) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}

export function SheetGrid({ store, tick }: { store: SheetStore; tick: number }) {
  const ref = useRef<HTMLDivElement>(null);
  const findRef = useRef<HTMLInputElement>(null);
  const [vp, setVp] = useState({ x: 0, y: 0, w: 0, h: 0 });
  const [sel, setSel] = useState<Sel>({ r: 0, c: 0, r2: 0, c2: 0 });
  const [query, setQuery] = useState('');
  const [findMsg, setFindMsg] = useState('');
  const dragRef = useRef<null | 'cell' | 'row' | 'col'>(null);

  const usedRows = Math.max(store.maxRow + 1, store.dims?.[0] ?? 0);
  const usedCols = Math.max(store.maxCol + 1, store.dims?.[1] ?? 0);
  const rowCount = Math.min(MAX_ROWS, Math.max(usedRows + 20, Math.ceil(vp.h / ROW_H)));
  const colCount = Math.min(MAX_COLS, Math.max(usedCols + 3, 26));
  const rowHeadW = Math.max(40, String(rowCount).length * 7 + 18);

  // Column left edges (prefix sums); recomputed only when widths or the column count change.
  const lefts = useMemo(() => {
    const w = new Float64Array(colCount).fill(charPx(store.defaultWidth));
    for (const [a, b, width, hidden] of store.colRanges) {
      for (let c = a; c <= Math.min(b, colCount - 1); c++) w[c] = hidden ? 0 : charPx(width);
    }
    const l = new Float64Array(colCount + 1);
    for (let c = 0; c < colCount; c++) l[c + 1] = l[c] + w[c];
    return l;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [colCount, store.colRanges, store.defaultWidth]);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const measure = () => setVp((v) => ({ ...v, w: el.clientWidth, h: el.clientHeight }));
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    measure();
    return () => ro.disconnect();
  }, []);

  const onScroll = () => {
    const el = ref.current!;
    setVp((v) => (v.x === el.scrollLeft && v.y === el.scrollTop ? v : { ...v, x: el.scrollLeft, y: el.scrollTop }));
  };

  const reveal = useCallback(
    (r: number, c: number) => {
      const el = ref.current;
      if (!el) return;
      const top = r * ROW_H;
      const bodyH = el.clientHeight - HEAD_H;
      if (top < el.scrollTop) el.scrollTop = top;
      else if (top + ROW_H > el.scrollTop + bodyH) el.scrollTop = top + ROW_H - bodyH;
      const left = lefts[Math.min(c, colCount - 1)];
      const right = lefts[Math.min(c + 1, colCount)];
      const bodyW = el.clientWidth - rowHeadW;
      if (left < el.scrollLeft) el.scrollLeft = left;
      else if (right > el.scrollLeft + bodyW) el.scrollLeft = right - bodyW;
    },
    [lefts, colCount, rowHeadW]
  );

  // Visible window.
  const bodyW = Math.max(0, vp.w - rowHeadW);
  const bodyH = Math.max(0, vp.h - HEAD_H);
  const r0 = Math.floor(vp.y / ROW_H);
  const r1 = Math.min(rowCount - 1, Math.floor((vp.y + bodyH) / ROW_H));
  const c0 = Math.min(colCount - 1, floorIdx(lefts, vp.x));
  let c1 = c0;
  while (c1 < colCount - 1 && lefts[c1 + 1] < vp.x + bodyW) c1++;

  const X = (c: number) => rowHeadW + lefts[c] - vp.x;
  const Y = (r: number) => HEAD_H + r * ROW_H - vp.y;

  // Merges touching the viewport (skipped when a sheet has an extreme number of them).
  const merges = useMemo(() => {
    const m = store.merges;
    const out: [number, number, number, number][] = [];
    for (let k = 0; k < m.length && out.length < 400; k += 4) {
      if (m[k + 2] >= r0 && m[k] <= r1 && m[k + 3] >= c0 && m[k + 1] <= c1) out.push([m[k], m[k + 1], m[k + 2], m[k + 3]]);
    }
    return out;
  }, [store.merges, r0, r1, c0, c1]);
  const inMerge = (r: number, c: number) => merges.find((g) => r >= g[0] && r <= g[2] && c >= g[1] && c <= g[3]);

  const cells: React.ReactNode[] = [];
  const cellBox = (key: string, r: number, c: number, w: number, h: number, ch: RowChunk, i: number) => {
    const align = store.align(ch, i);
    const err = ch.kinds[i] === K_ERR;
    cells.push(
      <div
        key={key}
        className="absolute px-1 truncate border-r border-b border-[var(--divider)] bg-[var(--bg-base)]"
        style={{
          left: X(c),
          top: Y(r),
          width: w,
          height: h,
          lineHeight: `${h - 1}px`,
          textAlign: align,
          color: err ? 'var(--removed-fg)' : undefined,
        }}
      >
        {store.text(ch, i)}
      </div>
    );
  };
  for (let r = r0; r <= r1 && r < rowCount; r++) {
    const hit = store.row(r);
    if (!hit) continue;
    const { ch, slot } = hit;
    const end = ch.starts[slot + 1];
    // Start one cell left of the viewport: its text may overflow into view.
    let i = SheetStore.seek(ch, slot, c0);
    if (i > ch.starts[slot]) i--;
    for (; i < end && ch.cols[i] <= c1; i++) {
      const c = ch.cols[i];
      const g = merges.length ? inMerge(r, c) : undefined;
      if (g) continue; // drawn below
      let w = lefts[c + 1] - lefts[c];
      if (!w) continue;
      // Left-aligned text spills into empty neighbours, like Excel.
      if (store.align(ch, i) === 'left') {
        const nextCol = i + 1 < end ? ch.cols[i + 1] : Math.min(colCount, c1 + 1);
        const stop = Math.min(nextCol, c1 + 1);
        if (stop > c + 1) w = lefts[stop] - lefts[c];
      }
      if (X(c) + w < rowHeadW) continue;
      cellBox(`${r}:${c}`, r, c, w, ROW_H, ch, i);
    }
  }
  for (const g of merges) {
    const hit = store.cell(g[0], g[1]);
    const w = lefts[g[3] + 1] - lefts[g[1]];
    const h = (g[2] - g[0] + 1) * ROW_H;
    if (hit) cellBox(`m${g[0]}:${g[1]}`, g[0], g[1], w, h, hit.ch, hit.i);
    else
      cells.push(
        <div
          key={`m${g[0]}:${g[1]}`}
          className="absolute border-r border-b border-[var(--divider)] bg-[var(--bg-base)]"
          style={{ left: X(g[1]), top: Y(g[0]), width: w, height: h }}
        />
      );
  }

  // Vertical gridlines (one per visible column; horizontal ones are a CSS background).
  const vlines: React.ReactNode[] = [];
  const colHeads: React.ReactNode[] = [];
  const S = norm(sel);
  for (let c = c0; c <= c1; c++) {
    const w = lefts[c + 1] - lefts[c];
    if (!w) continue;
    vlines.push(<div key={c} className="absolute top-0 bottom-0 w-px bg-[var(--divider)]" style={{ left: X(c + 1) - 1 }} />);
    const on = c >= S.c1 && c <= S.c2;
    colHeads.push(
      <div
        key={c}
        data-col={c}
        className={`absolute top-0 flex items-center justify-center border-r border-b border-[var(--divider)] text-[11px] select-none ${
          on ? 'bg-[var(--bg-active)] text-[var(--text-primary)]' : 'bg-[var(--bg-sidebar)] text-[var(--text-dim)]'
        }`}
        style={{ left: X(c), width: w, height: HEAD_H }}
      >
        {colName(c)}
      </div>
    );
  }
  const rowHeads: React.ReactNode[] = [];
  for (let r = r0; r <= r1; r++) {
    const on = r >= S.r1 && r <= S.r2;
    rowHeads.push(
      <div
        key={r}
        data-row={r}
        className={`absolute left-0 flex items-center justify-end pr-2 border-r border-b border-[var(--divider)] text-[11px] tabular-nums select-none ${
          on ? 'bg-[var(--bg-active)] text-[var(--text-primary)]' : 'bg-[var(--bg-sidebar)] text-[var(--text-dim)]'
        }`}
        style={{ top: Y(r), width: rowHeadW, height: ROW_H }}
      >
        {r + 1}
      </div>
    );
  }

  // Selection rectangle and active cell.
  const selBox = {
    left: X(S.c1),
    top: Y(S.r1),
    width: lefts[Math.min(S.c2 + 1, colCount)] - lefts[S.c1],
    height: (S.r2 - S.r1 + 1) * ROW_H,
  };
  const multi = S.r1 !== S.r2 || S.c1 !== S.c2;

  // Hit-testing for mouse selection.
  const hitTest = (e: React.MouseEvent) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const x = e.clientX - rect.left;
    const y = e.clientY - rect.top;
    const c = Math.min(colCount - 1, floorIdx(lefts, x - rowHeadW + vp.x));
    const r = Math.min(rowCount - 1, Math.max(0, Math.floor((y - HEAD_H + vp.y) / ROW_H)));
    return { r, c, inColHead: y < HEAD_H, inRowHead: x < rowHeadW };
  };
  const lastRow = Math.max(usedRows - 1, 0);
  const lastCol = Math.max(usedCols - 1, 0);
  const onMouseDown = (e: React.MouseEvent) => {
    if (e.button !== 0) return;
    ref.current?.focus({ preventScroll: true });
    const h = hitTest(e);
    if (h.inColHead && h.inRowHead) {
      setSel({ r: 0, c: 0, r2: lastRow, c2: lastCol });
      return;
    }
    if (h.inColHead) {
      dragRef.current = 'col';
      setSel((s) => (e.shiftKey ? { ...s, r: 0, r2: lastRow, c2: h.c } : { r: 0, c: h.c, r2: lastRow, c2: h.c }));
    } else if (h.inRowHead) {
      dragRef.current = 'row';
      setSel((s) => (e.shiftKey ? { ...s, c: 0, c2: lastCol, r2: h.r } : { r: h.r, c: 0, r2: h.r, c2: lastCol }));
    } else {
      dragRef.current = 'cell';
      setSel((s) => (e.shiftKey ? { ...s, r2: h.r, c2: h.c } : { r: h.r, c: h.c, r2: h.r, c2: h.c }));
    }
  };
  const onMouseMove = (e: React.MouseEvent) => {
    const d = dragRef.current;
    if (!d || !(e.buttons & 1)) return;
    const h = hitTest(e);
    setSel((s) => (d === 'col' ? { ...s, c2: h.c } : d === 'row' ? { ...s, r2: h.r } : { ...s, r2: h.r, c2: h.c }));
  };

  const copy = () => {
    const { r1: a, c1: b, r2: c, c2: d } = norm(sel);
    if ((c - a + 1) * (d - b + 1) > 2_000_000) return;
    const lines: string[] = [];
    let curRow = a;
    let line: string[] = [];
    const flushTo = (r: number) => {
      while (curRow < r) {
        lines.push(line.join('\t'));
        line = [];
        curRow++;
      }
    };
    store.each(a, b, c, d, (r, col, ch, i) => {
      flushTo(r);
      while (line.length < col - b) line.push('');
      const t = store.text(ch, i);
      line.push(/[\t\n"]/.test(t) ? `"${t.replace(/"/g, '""')}"` : t);
    });
    flushTo(c + 1);
    void navigator.clipboard?.writeText(lines.join('\n'));
  };

  const find = (back = false) => {
    const q = query.trim().toLowerCase();
    if (!q) return;
    type P = [number, number];
    const at = { first: null as P | null, last: null as P | null, next: null as P | null, prev: null as P | null };
    store.each(0, 0, MAX_ROWS, MAX_COLS, (r, c, ch, i) => {
      if (!store.text(ch, i).toLowerCase().includes(q)) return;
      at.first ??= [r, c];
      at.last = [r, c];
      if (r < sel.r || (r === sel.r && c < sel.c)) at.prev = [r, c];
      if (!back && (r > sel.r || (r === sel.r && c > sel.c))) {
        at.next = [r, c];
        return false;
      }
    });
    // Wrap around at either end.
    const hit = back ? at.prev ?? at.last : at.next ?? at.first;
    if (!hit) {
      setFindMsg('No matches');
      return;
    }
    setFindMsg('');
    setSel({ r: hit[0], c: hit[1], r2: hit[0], c2: hit[1] });
    reveal(hit[0], hit[1]);
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    const mod = e.ctrlKey || e.metaKey;
    if (mod && e.key.toLowerCase() === 'c') {
      e.preventDefault();
      copy();
      return;
    }
    if (mod && e.key.toLowerCase() === 'f') {
      e.preventDefault();
      findRef.current?.focus();
      findRef.current?.select();
      return;
    }
    if (mod && e.key.toLowerCase() === 'a') {
      e.preventDefault();
      setSel({ r: 0, c: 0, r2: lastRow, c2: lastCol });
      return;
    }
    const page = Math.max(1, Math.floor(bodyH / ROW_H) - 1);
    let { r2: r, c2: c } = sel;
    switch (e.key) {
      case 'ArrowUp': r = mod ? 0 : r - 1; break;
      case 'ArrowDown': r = mod ? lastRow : r + 1; break;
      case 'ArrowLeft': c = mod ? 0 : c - 1; break;
      case 'ArrowRight': c = mod ? lastCol : c + 1; break;
      case 'PageUp': r -= page; break;
      case 'PageDown': r += page; break;
      case 'Home': c = 0; if (mod) r = 0; break;
      case 'End': c = lastCol; if (mod) r = lastRow; break;
      case 'Enter': r += e.shiftKey ? -1 : 1; break;
      case 'Tab': c += e.shiftKey ? -1 : 1; break;
      default: return;
    }
    e.preventDefault();
    r = Math.max(0, Math.min(rowCount - 1, r));
    c = Math.max(0, Math.min(colCount - 1, c));
    const extend = e.shiftKey && e.key !== 'Enter' && e.key !== 'Tab';
    setSel((s) => (extend ? { ...s, r2: r, c2: c } : { r, c, r2: r, c2: c }));
    reveal(r, c);
  };

  // Formula bar content for the active cell.
  const activeRef = store.cell(sel.r, sel.c);
  const fx = activeRef ? store.formula(activeRef.ch, activeRef.i) : null;
  const shown = activeRef ? (fx != null ? `=${fx}` : store.raw(activeRef.ch, activeRef.i)) : '';

  // Live stats for multi-cell selections (bounded so huge selections stay instant).
  const stats = useMemo(() => {
    if (!multi) return null;
    const { r1: a, c1: b, r2: c, c2: d } = S;
    let count = 0;
    let nums = 0;
    let sum = 0;
    let seen = 0;
    store.each(a, b, c, d, (_r, _c, ch, i) => {
      if (++seen > 3_000_000) return false;
      count++;
      if (ch.kinds[i] === K_NUM) {
        nums++;
        sum += ch.nums[i];
      }
    });
    return { count, nums, sum };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [multi, S.r1, S.c1, S.r2, S.c2, tick]);
  const fmtStat = (v: number) => (Number.isInteger(v) ? v.toLocaleString() : v.toLocaleString(undefined, { maximumFractionDigits: 4 }));

  const totalW = rowHeadW + lefts[colCount];
  const totalH = HEAD_H + rowCount * ROW_H;
  const address = multi ? `${colName(S.c1)}${S.r1 + 1}:${colName(S.c2)}${S.r2 + 1}` : `${colName(sel.c)}${sel.r + 1}`;

  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <div className="flex items-center gap-2 h-8 px-2 border-b border-[var(--divider)] bg-[var(--bg-sidebar)] shrink-0 text-[12px]">
        <span className="w-24 shrink-0 px-1.5 h-6 leading-6 rounded border border-[var(--border)] bg-[var(--bg-base)] font-mono text-[11px] text-[var(--text-muted)] truncate">
          {address}
        </span>
        <span className="text-[var(--text-dim)] italic font-serif shrink-0">fx</span>
        <span className="flex-1 min-w-0 truncate font-mono text-[12px] text-[var(--text-primary)] select-text" title={shown}>
          {shown}
        </span>
        <div className="flex items-center gap-1 h-6 px-1.5 rounded border border-[var(--border)] bg-[var(--bg-base)] shrink-0">
          <Search size={12} className="text-[var(--text-dim)]" />
          <input
            ref={findRef}
            value={query}
            onChange={(e) => {
              setQuery(e.target.value);
              setFindMsg('');
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                find(e.shiftKey);
              } else if (e.key === 'Escape') ref.current?.focus();
            }}
            placeholder="Find (Enter / Shift+Enter)"
            spellCheck={false}
            className="w-44 bg-transparent outline-none text-[11.5px] text-[var(--text-primary)] placeholder:text-[var(--text-dim)]"
          />
          {findMsg && <span className="text-[10.5px] text-[var(--text-dim)] whitespace-nowrap">{findMsg}</span>}
        </div>
      </div>
      <div
        ref={ref}
        tabIndex={0}
        onScroll={onScroll}
        onKeyDown={onKeyDown}
        className="relative flex-1 min-h-0 overflow-auto outline-none text-[12px] text-[var(--text-primary)]"
      >
        <div
          className="sticky left-0 top-0 overflow-hidden cursor-cell"
          style={{
            width: vp.w,
            height: vp.h,
            marginBottom: -vp.h,
            backgroundImage: 'linear-gradient(to bottom, transparent calc(100% - 1px), var(--divider) calc(100% - 1px))',
            backgroundSize: `100% ${ROW_H}px`,
            backgroundPosition: `0 ${HEAD_H - (vp.y % ROW_H)}px`,
          }}
          onMouseDown={onMouseDown}
          onMouseMove={onMouseMove}
          onMouseUp={() => (dragRef.current = null)}
        >
          {vlines}
          {cells}
          <div
            className="absolute pointer-events-none border-2 border-[var(--accent)]"
            style={{
              ...selBox,
              background: multi ? 'color-mix(in srgb, var(--accent) 12%, transparent)' : undefined,
            }}
          />
          {colHeads}
          {rowHeads}
          <div
            className="absolute left-0 top-0 border-r border-b border-[var(--divider)] bg-[var(--bg-sidebar)]"
            style={{ width: rowHeadW, height: HEAD_H }}
            title="Select all"
          />
        </div>
        <div style={{ width: totalW, height: totalH }} />
      </div>
      {stats && (
        <div className="flex items-center justify-end gap-4 h-6 px-3 border-t border-[var(--divider)] bg-[var(--bg-sidebar)] text-[11px] text-[var(--text-muted)] tabular-nums shrink-0">
          {stats.nums > 0 && <span>Average: {fmtStat(stats.sum / stats.nums)}</span>}
          <span>Count: {stats.count.toLocaleString()}</span>
          {stats.nums > 0 && <span>Sum: {fmtStat(stats.sum)}</span>}
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Workbook (.xlsx / .xlsm)

/** Re-render at most once per frame while chunks stream in. */
function useFrameTick() {
  const [tick, setTick] = useState(0);
  const pending = useRef(false);
  const bump = useCallback(() => {
    if (pending.current) return;
    pending.current = true;
    requestAnimationFrame(() => {
      pending.current = false;
      setTick((t) => t + 1);
    });
  }, []);
  return [tick, bump] as const;
}

export default function SheetViewer({
  path,
  size,
  version,
  onInfo,
}: {
  path: string;
  size: number;
  version?: number;
  onInfo: (s: string) => void;
}) {
  const workerRef = useRef<Worker | null>(null);
  const reqRef = useRef(0);
  const bookRef = useRef<{ sheets: SheetInfo[]; date1904: boolean; xfFormats: string[]; sst: string[] } | null>(null);
  const [sheets, setSheets] = useState<SheetInfo[] | null>(null);
  const [active, setActive] = useState(-1);
  const [store, setStore] = useState<SheetStore | null>(null);
  /** The store being filled; mutated in place as messages arrive (`tick` re-renders the grid). */
  const storeRef = useRef<SheetStore | null>(null);
  const [progress, setProgress] = useState<{ rows: number; done: boolean; truncated: boolean; cells: number }>({ rows: 0, done: false, truncated: false, cells: 0 });
  const [error, setError] = useState<string | null>(null);
  const [tick, bump] = useFrameTick();
  const infoRef = useRef(onInfo);
  infoRef.current = onInfo;

  const openSheet = useCallback((index: number) => {
    const w = workerRef.current;
    const book = bookRef.current;
    if (!w || !book) return;
    const id = ++reqRef.current;
    const s = new SheetStore();
    s.sst = book.sst;
    s.format = makeFormatter(book.xfFormats, book.date1904);
    book.xfFormats.forEach((code, i) => code === '@' && s.textStyles.add(i));
    storeRef.current = s;
    setStore(s);
    setActive(index);
    setError(null);
    setProgress({ rows: 0, done: false, truncated: false, cells: 0 });
    w.postMessage({ type: 'sheet', id, index } satisfies WorkerIn);
  }, []);

  useEffect(() => {
    const w = newWorker();
    workerRef.current = w;
    w.onmessage = (ev: MessageEvent<WorkerOut>) => {
      const m = ev.data;
      if ('id' in m && m.id !== undefined && m.id !== reqRef.current) return; // stale sheet
      const s = storeRef.current;
      switch (m.type) {
        case 'book': {
          bookRef.current = { ...m, sst: [] };
          setSheets(m.sheets);
          openSheet(Math.max(0, m.sheets.findIndex((x) => !x.hidden && x.path)));
          break;
        }
        case 'sst':
          if (bookRef.current) bookRef.current.sst = m.strings;
          if (s) s.sst = m.strings;
          bump();
          break;
        case 'meta':
          if (s) {
            s.colRanges = m.cols;
            s.defaultWidth = m.defaultWidth;
            s.dims = m.dims;
          }
          bump();
          break;
        case 'chunk':
          s?.add(m.chunk);
          setProgress((p) => ({ ...p, rows: m.rows }));
          bump();
          break;
        case 'merges':
          if (s) s.merges = m.merges;
          bump();
          break;
        case 'done':
          setProgress({ rows: m.rows, done: true, truncated: m.truncated, cells: m.cells });
          bump();
          break;
        case 'error':
          setError(m.message);
          break;
      }
    };
    w.postMessage({ type: 'open', url: new URL(rawUrl(path, version), location.href).href, size } satisfies WorkerIn);
    return () => {
      w.terminate();
      workerRef.current = null;
    };
  }, [path, version, size, openSheet, bump]);

  // Header label: sheet count and rows parsed so far.
  useEffect(() => {
    if (!sheets || active < 0) return;
    const rows = progress.rows.toLocaleString();
    infoRef.current(
      `${sheets.length} sheet${sheets.length === 1 ? '' : 's'} · ${rows} row${progress.rows === 1 ? '' : 's'}${progress.done ? '' : '…'}`
    );
  }, [sheets, active, progress.rows, progress.done]);

  if (error && !store?.chunks.length) {
    return <div className="flex-1 flex items-center justify-center px-6 text-center text-xs text-[var(--removed-fg)]">{error}</div>;
  }
  if (!sheets || !store) {
    return <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">Opening workbook…</div>;
  }

  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <SheetGrid key={active} store={store} tick={tick} />
      <div className="flex items-center h-7 border-t border-[var(--divider)] bg-[var(--bg-sidebar)] shrink-0 text-[11.5px]">
        <div className="flex-1 min-w-0 flex items-stretch h-full overflow-x-auto">
          {sheets.map((s, i) => (
            <button
              key={i}
              onClick={() => i !== active && s.path && openSheet(i)}
              disabled={!s.path}
              title={!s.path ? 'Chart sheet' : s.hidden ? 'Hidden sheet' : s.name}
              className={`px-3 whitespace-nowrap border-r border-[var(--divider)] cursor-pointer disabled:cursor-default disabled:opacity-40 ${
                i === active
                  ? 'bg-[var(--bg-base)] text-[var(--text-primary)] font-medium shadow-[inset_0_2px_0_var(--accent)]'
                  : 'text-[var(--text-muted)] hover:bg-[var(--bg-hover)]'
              } ${s.hidden ? 'italic' : ''}`}
            >
              {s.name}
            </button>
          ))}
        </div>
        <span className="px-3 text-[11px] text-[var(--text-dim)] tabular-nums whitespace-nowrap">
          {error
            ? error
            : progress.truncated
            ? `First ${progress.cells.toLocaleString()} cells shown`
            : progress.done
            ? `${progress.rows.toLocaleString()} rows`
            : `Loading… ${progress.rows.toLocaleString()} rows`}
        </span>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// CSV / TSV preview (used by the editor's Preview mode)

/** Pick the delimiter that splits the first lines most consistently. */
export function sniffDelimiter(text: string, path: string): string {
  if (/\.tsv$/i.test(path) || /\.tab$/i.test(path)) return '\t';
  const sample = text.slice(0, 20_000).split(/\r?\n/).slice(0, 20).filter(Boolean);
  let best = ',';
  let bestScore = -1;
  for (const d of [',', ';', '\t', '|']) {
    const counts = sample.map((l) => l.replace(/"[^"]*"/g, '').split(d).length - 1);
    if (!counts.length || counts[0] === 0) continue;
    const same = counts.filter((n) => n === counts[0]).length;
    const score = same * 100 + counts[0];
    if (score > bestScore) {
      bestScore = score;
      best = d;
    }
  }
  return best;
}

export function CsvPreview({ text, path }: { text: string; path: string }) {
  const [store, setStore] = useState<SheetStore | null>(null);
  const [tick, bump] = useFrameTick();
  const [status, setStatus] = useState('');

  useEffect(() => {
    const w = newWorker();
    const s = new SheetStore();
    setStore(s);
    setStatus('');
    w.onmessage = (ev: MessageEvent<WorkerOut>) => {
      const m = ev.data;
      if (m.type === 'chunk') {
        s.add(m.chunk);
        bump();
      } else if (m.type === 'done') {
        setStatus(`${m.rows.toLocaleString()} rows${m.truncated ? ' (truncated)' : ''}`);
        bump();
        w.terminate();
      } else if (m.type === 'error') setStatus(m.message);
    };
    const delimiter = sniffDelimiter(text, path);
    w.postMessage({ type: 'csv', id: 0, text, delimiter } satisfies WorkerIn);
    return () => w.terminate();
  }, [text, path, bump]);

  if (!store) return null;
  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <SheetGrid store={store} tick={tick} />
      {status && (
        <div className="h-6 px-3 flex items-center justify-end border-t border-[var(--divider)] bg-[var(--bg-sidebar)] text-[11px] text-[var(--text-dim)] tabular-nums shrink-0">
          {status}
        </div>
      )}
    </div>
  );
}
