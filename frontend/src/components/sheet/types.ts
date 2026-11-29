/** Shared between the sheet worker and the grid. Cells travel as typed arrays (transferred, not copied). */

export const K_NUM = 1;
/** `nums[i]` indexes the workbook's shared strings. */
export const K_SST = 2;
/** `nums[i]` indexes the chunk's own `strings`. */
export const K_STR = 3;
export const K_BOOL = 4;
/** Error value (`#N/A`, …); text in the chunk's `strings`. */
export const K_ERR = 5;

/** A block of consecutive non-empty rows in CSR form: row `rows[i]` owns cells `starts[i]..starts[i+1]`. */
export interface RowChunk {
  rows: Uint32Array;
  starts: Uint32Array;
  cols: Uint16Array;
  kinds: Uint8Array;
  nums: Float64Array;
  styles: Uint16Array;
  /** Index into `strings` of the cell's formula, or -1. */
  formulas: Int32Array;
  strings: string[];
  maxCol: number;
}

export interface SheetInfo {
  name: string;
  hidden: boolean;
  /** Null for chart sheets and other parts without cells. */
  path: string | null;
}

export type WorkerIn =
  | { type: 'open'; url: string; size: number }
  | { type: 'sheet'; id: number; index: number }
  | { type: 'csv'; id: number; text: string; delimiter: string };

export type WorkerOut =
  | { type: 'book'; sheets: SheetInfo[]; date1904: boolean; xfFormats: string[] }
  | { type: 'sst'; strings: string[] }
  /** Column widths as `[firstCol, lastCol, widthInChars, hidden]`; sent before the first row. */
  | { type: 'meta'; id: number; cols: [number, number, number, number][]; defaultWidth: number; dims: [number, number] | null }
  | { type: 'chunk'; id: number; chunk: RowChunk; rows: number }
  /** Flat `[r1, c1, r2, c2, …]`. */
  | { type: 'merges'; id: number; merges: number[] }
  | { type: 'done'; id: number; rows: number; cells: number; truncated: boolean }
  | { type: 'error'; id?: number; message: string };
