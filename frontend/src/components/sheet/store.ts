import { K_BOOL, K_ERR, K_NUM, K_SST, K_STR, type RowChunk } from './types';
import { general, type NumFormatter } from './format';

export type Align = 'left' | 'right' | 'center';

/** Where a cell lives: chunk + cell index. */
export interface CellRef {
  ch: RowChunk;
  i: number;
}

/**
 * Sheet cells as received from the worker: a list of row chunks (sorted, non-overlapping) plus the
 * shared strings. Lookups are two binary searches (chunk, then row) and one more for the column.
 */
export class SheetStore {
  chunks: RowChunk[] = [];
  private firstRows: number[] = [];
  sst: string[] = [];
  maxRow = -1;
  maxCol = -1;
  /** Width in px per column range, from the sheet's `<cols>`. */
  colRanges: [number, number, number, number][] = [];
  defaultWidth = 8.43;
  dims: [number, number] | null = null;
  merges: number[] = [];
  format: NumFormatter = (v) => general(v);
  textStyles: Set<number> = new Set();

  add(c: RowChunk) {
    this.chunks.push(c);
    this.firstRows.push(c.rows[0]);
    this.maxRow = Math.max(this.maxRow, c.rows[c.rows.length - 1]);
    this.maxCol = Math.max(this.maxCol, c.maxCol);
  }

  /** Chunk and row slot of row `r`, or null when the row has no cells. */
  row(r: number): { ch: RowChunk; slot: number } | null {
    const f = this.firstRows;
    let lo = 0;
    let hi = f.length - 1;
    let ci = -1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if (f[mid] <= r) {
        ci = mid;
        lo = mid + 1;
      } else hi = mid - 1;
    }
    if (ci < 0) return null;
    const ch = this.chunks[ci];
    const rows = ch.rows;
    lo = 0;
    hi = rows.length - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      const v = rows[mid];
      if (v === r) return { ch, slot: mid };
      if (v < r) lo = mid + 1;
      else hi = mid - 1;
    }
    return null;
  }

  /** First cell index in a row with column >= `c` (may be the row end). */
  static seek(ch: RowChunk, slot: number, c: number): number {
    let lo = ch.starts[slot];
    let hi = ch.starts[slot + 1];
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (ch.cols[mid] < c) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  cell(r: number, c: number): CellRef | null {
    const hit = this.row(r);
    if (!hit) return null;
    const i = SheetStore.seek(hit.ch, hit.slot, c);
    return i < hit.ch.starts[hit.slot + 1] && hit.ch.cols[i] === c ? { ch: hit.ch, i } : null;
  }

  text(ch: RowChunk, i: number): string {
    const n = ch.nums[i];
    switch (ch.kinds[i]) {
      case K_NUM:
        return this.format(n, ch.styles[i]);
      case K_SST:
        return this.sst[n] ?? '';
      case K_STR:
      case K_ERR:
        return ch.strings[n];
      case K_BOOL:
        return n ? 'TRUE' : 'FALSE';
    }
    return '';
  }

  align(ch: RowChunk, i: number): Align {
    const k = ch.kinds[i];
    if (k === K_NUM) return this.textStyles.has(ch.styles[i]) ? 'left' : 'right';
    if (k === K_BOOL || k === K_ERR) return 'center';
    return 'left';
  }

  formula(ch: RowChunk, i: number): string | null {
    const f = ch.formulas[i];
    return f >= 0 ? ch.strings[f] : null;
  }

  /** Raw value for the formula bar: unformatted numbers, like Excel. */
  raw(ch: RowChunk, i: number): string {
    if (ch.kinds[i] === K_NUM) {
      const shown = this.format(ch.nums[i], ch.styles[i]);
      // Dates / times keep their formatted form; plain numbers show full precision.
      return /[a-z/:]/i.test(shown) && !/E[+-]/.test(shown) ? shown : general(ch.nums[i]);
    }
    return this.text(ch, i);
  }

  /** Visit non-empty cells in a rectangle, row by row. Return false from `fn` to stop. */
  each(r1: number, c1: number, r2: number, c2: number, fn: (r: number, c: number, ch: RowChunk, i: number) => boolean | void) {
    for (let ci = 0; ci < this.chunks.length; ci++) {
      const ch = this.chunks[ci];
      if (ch.rows[ch.rows.length - 1] < r1) continue;
      if (ch.rows[0] > r2) break;
      for (let s = 0; s < ch.rows.length; s++) {
        const r = ch.rows[s];
        if (r < r1) continue;
        if (r > r2) return;
        const end = ch.starts[s + 1];
        for (let i = SheetStore.seek(ch, s, c1); i < end && ch.cols[i] <= c2; i++) {
          if (fn(r, ch.cols[i], ch, i) === false) return;
        }
      }
    }
  }
}
