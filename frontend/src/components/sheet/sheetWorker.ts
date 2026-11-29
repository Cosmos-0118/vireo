/// <reference lib="webworker" />
/**
 * Workbook parser, off the main thread. Reads only the parts it needs from the .xlsx (Range
 * requests), inflates them with the native DecompressionStream, tokenizes the XML as it streams in,
 * and posts cells as typed-array chunks (transferred, zero-copy) so the grid paints the first rows
 * while the rest is still arriving.
 */
import { listZip, openEntry, type ZipEntry } from '../../utils/zipIndex';
import { attr, colOf, decode, rangeOf, scanXml, unescapeOoxml } from './xml';
import { K_BOOL, K_ERR, K_NUM, K_SST, K_STR, type RowChunk, type SheetInfo, type WorkerIn, type WorkerOut } from './types';

const ctx = self as unknown as DedicatedWorkerGlobalScope;
const post = (m: WorkerOut, transfer: Transferable[] = []) => ctx.postMessage(m, transfer);

/** ~15 bytes per cell in memory; past this a sheet is shown truncated. */
const MAX_CELLS = 6_000_000;
const CAP = 80_000; // > FLUSH_AT + the widest possible row (16 384 cells)
const FLUSH_AT = 60_000;

// Built-in number formats (ECMA-376 §18.8.30) that Excel doesn't write into styles.xml.
const BUILTIN_FMT: Record<number, string> = {
  0: 'General', 1: '0', 2: '0.00', 3: '#,##0', 4: '#,##0.00', 9: '0%', 10: '0.00%', 11: '0.00E+00',
  12: '# ?/?', 13: '# ??/??', 14: 'm/d/yyyy', 15: 'd-mmm-yy', 16: 'd-mmm', 17: 'mmm-yy', 18: 'h:mm AM/PM',
  19: 'h:mm:ss AM/PM', 20: 'h:mm', 21: 'h:mm:ss', 22: 'm/d/yyyy h:mm', 37: '#,##0 ;(#,##0)',
  38: '#,##0 ;[Red](#,##0)', 39: '#,##0.00;(#,##0.00)', 40: '#,##0.00;[Red](#,##0.00)', 45: 'mm:ss',
  46: '[h]:mm:ss', 47: 'mm:ss.0', 48: '##0.0E+0', 49: '@',
};

class ChunkBuilder {
  private rows: number[] = [];
  private starts: number[] = [];
  private cols = new Uint16Array(CAP);
  private kinds = new Uint8Array(CAP);
  private nums = new Float64Array(CAP);
  private styles = new Uint16Array(CAP);
  private formulas = new Int32Array(CAP);
  private strings: string[] = [];
  private n = 0;
  private rowStart = 0;
  private row = -1;
  private open = false;
  private first = true;
  private maxCol = -1;
  totalRows = 0;
  totalCells = 0;
  full = false;

  constructor(private id: number) {}

  startRow(r: number) {
    if (this.open) this.endRow();
    this.row = r;
    this.rowStart = this.n;
    this.open = true;
  }

  private str(s: string) {
    this.strings.push(s);
    return this.strings.length - 1;
  }

  cell(col: number, kind: number, num: number, text: string | null, style: number, formula: string | null) {
    if (this.full || col < 0 || col > 0xffff) return;
    if (!this.open) this.startRow(this.row + 1);
    const i = this.n++;
    this.cols[i] = col;
    this.kinds[i] = kind;
    this.nums[i] = text != null ? this.str(text) : num;
    this.styles[i] = style;
    this.formulas[i] = formula ? this.str(formula) : -1;
    if (col > this.maxCol) this.maxCol = col;
  }

  endRow() {
    if (!this.open) return;
    this.open = false;
    if (this.n > this.rowStart) {
      this.rows.push(this.row);
      this.starts.push(this.rowStart);
      this.totalRows++;
    }
    // Small first chunk so the first screen paints immediately.
    if (this.n >= FLUSH_AT || this.rows.length >= 4096 || (this.first && this.rows.length >= 100)) this.flush();
  }

  flush() {
    if (this.open) this.endRow();
    if (!this.rows.length) return;
    const n = this.n;
    const chunk: RowChunk = {
      rows: Uint32Array.from(this.rows),
      starts: Uint32Array.from([...this.starts, n]),
      cols: this.cols.slice(0, n),
      kinds: this.kinds.slice(0, n),
      nums: this.nums.slice(0, n),
      styles: this.styles.slice(0, n),
      formulas: this.formulas.slice(0, n),
      strings: this.strings,
      maxCol: this.maxCol,
    };
    this.totalCells += n;
    if (this.totalCells >= MAX_CELLS) this.full = true;
    post({ type: 'chunk', id: this.id, chunk, rows: this.totalRows }, [
      chunk.rows.buffer, chunk.starts.buffer, chunk.cols.buffer, chunk.kinds.buffer,
      chunk.nums.buffer, chunk.styles.buffer, chunk.formulas.buffer,
    ]);
    this.rows = [];
    this.starts = [];
    this.strings = [];
    this.n = 0;
    this.rowStart = 0;
    this.first = false;
  }
}

// ---------------------------------------------------------------------------------------------
// Workbook

interface Book {
  url: string;
  entries: Map<string, ZipEntry>;
  sheets: SheetInfo[];
}

let book: Book | null = null;
let current: { id: number; ctrl: AbortController } | null = null;

const text = (s: ReadableStream<Uint8Array>): ReadableStream<string> =>
  s.pipeThrough(new TextDecoderStream() as unknown as ReadableWritablePair<string, Uint8Array>);

function entry(path: string): ZipEntry | undefined {
  const e = book!.entries.get(path);
  if (e) return e;
  const low = path.toLowerCase(); // some writers differ in case
  for (const [k, v] of book!.entries) if (k.toLowerCase() === low) return v;
  return undefined;
}

/** Resolve a relationship target against the folder of the part that owns it. */
function resolve(base: string, target: string): string {
  if (target.startsWith('/')) return target.slice(1);
  const parts = base.split('/').slice(0, -1);
  for (const seg of target.split('/')) {
    if (seg === '..') parts.pop();
    else if (seg && seg !== '.') parts.push(seg);
  }
  return parts.join('/');
}

async function rels(url: string, part: string, signal: AbortSignal) {
  const slash = part.lastIndexOf('/');
  const path = `${part.slice(0, slash + 1)}_rels/${part.slice(slash + 1)}.rels`;
  const out = new Map<string, { target: string; type: string }>();
  const e = entry(path);
  if (!e) return out;
  await scanXml(text(await openEntry(url, e, signal)), {
    open(name, a) {
      if (name !== 'Relationship') return;
      const id = attr(a, 'Id');
      const target = attr(a, 'Target');
      if (id && target && attr(a, 'TargetMode') !== 'External') out.set(id, { target: resolve(part, target), type: attr(a, 'Type') ?? '' });
    },
    close() {},
    text() {},
  });
  return out;
}

async function openBook(url: string, size: number) {
  const signal = new AbortController().signal;
  const { entries } = await listZip(url, size, signal).catch(() => {
    throw new Error('Not an Open XML workbook (password-protected and legacy .xls files are not ZIP based)');
  });
  book = { url, entries: new Map(entries.map((e) => [e.name, e])), sheets: [] };

  const root = await rels(url, '', signal); // _rels/.rels
  const wbPath = [...root.values()].find((r) => r.type.endsWith('/officeDocument'))?.target ?? 'xl/workbook.xml';
  const wb = entry(wbPath);
  if (!wb) throw new Error('No workbook part found');
  const wbRels = await rels(url, wbPath, signal);

  let date1904 = false;
  const sheets: SheetInfo[] = [];
  await scanXml(text(await openEntry(url, wb, signal)), {
    open(name, a) {
      if (name === 'workbookPr') {
        const v = attr(a, 'date1904');
        date1904 = v === '1' || v === 'true';
      } else if (name === 'sheet') {
        const rel = wbRels.get(attr(a, 'r:id') ?? '');
        const isWorksheet = !!rel && /\/worksheet$/.test(rel.type);
        sheets.push({
          name: attr(a, 'name') ?? `Sheet${sheets.length + 1}`,
          hidden: (attr(a, 'state') ?? 'visible') !== 'visible',
          path: isWorksheet ? rel!.target : null,
        });
      }
    },
    close() {},
    text() {},
  });
  book.sheets = sheets;

  const relOf = (t: string) => [...wbRels.values()].find((r) => r.type.endsWith(t))?.target;
  const stylesPath = relOf('/styles');
  const xfFormats = stylesPath && entry(stylesPath) ? await parseStyles(url, entry(stylesPath)!, signal) : [];
  post({ type: 'book', sheets, date1904, xfFormats });

  // Shared strings stream in parallel with the first sheet (cells only hold their indexes).
  const sstPath = relOf('/sharedStrings');
  const sst = sstPath ? entry(sstPath) : undefined;
  if (sst) parseSst(url, sst, signal).catch((e: Error) => post({ type: 'error', message: e.message }));
  else post({ type: 'sst', strings: [] });
}

async function parseStyles(url: string, e: ZipEntry, signal: AbortSignal): Promise<string[]> {
  const custom = new Map<number, string>();
  const xfs: string[] = [];
  let inXfs = false;
  await scanXml(text(await openEntry(url, e, signal)), {
    open(name, a) {
      if (name === 'numFmt') {
        const id = Number(attr(a, 'numFmtId'));
        const code = attr(a, 'formatCode');
        if (Number.isFinite(id) && code != null) custom.set(id, code);
      } else if (name === 'cellXfs') inXfs = true;
      else if (name === 'xf' && inXfs) {
        const id = Number(attr(a, 'numFmtId') ?? 0);
        xfs.push(custom.get(id) ?? BUILTIN_FMT[id] ?? 'General');
      }
    },
    close(name) {
      if (name === 'cellXfs') inXfs = false;
    },
    text() {},
  });
  return xfs;
}

async function parseSst(url: string, e: ZipEntry, signal: AbortSignal) {
  const strings: string[] = [];
  let cur = '';
  let raw = '';
  let capture = false;
  let phonetic = false;
  await scanXml(text(await openEntry(url, e, signal)), {
    open(name, _a, self) {
      if (name === 'si') cur = '';
      else if (name === 'rPh') phonetic = !self;
      else if (name === 't' && !phonetic && !self) {
        capture = true;
        raw = '';
      }
    },
    close(name) {
      if (name === 't' && capture) {
        cur += raw;
        capture = false;
      } else if (name === 'rPh') phonetic = false;
      else if (name === 'si') strings.push(unescapeOoxml(decode(cur)));
    },
    text(s) {
      if (capture) raw += s;
    },
  });
  post({ type: 'sst', strings });
}

async function parseSheet(id: number, index: number) {
  current?.ctrl.abort();
  const ctrl = new AbortController();
  current = { id, ctrl };
  const info = book?.sheets[index];
  const e = info?.path ? entry(info.path) : undefined;
  if (!book || !e) {
    post({ type: 'error', id, message: info && !info.path ? 'Chart sheets have no cells to show' : 'Sheet not found' });
    return;
  }
  const b = new ChunkBuilder(id);
  const cols: [number, number, number, number][] = [];
  const merges: number[] = [];
  let defaultWidth = 8.43;
  let dims: [number, number] | null = null;
  let metaSent = false;
  const sendMeta = () => {
    if (metaSent) return;
    metaSent = true;
    post({ type: 'meta', id, cols, defaultWidth, dims });
  };

  let row = -1;
  let col = -1;
  let t = '';
  let s = 0;
  let inCell = false;
  let inIs = false;
  let phonetic = false;
  let cap = 0; // 1 <v>, 2 <f>, 3 <is><t>
  let buf = '';
  let v: string | null = null;
  let f: string | null = null;
  let inl = '';

  await scanXml(
    text(await openEntry(book.url, e, ctrl.signal)),
    {
      open(name, a, self) {
        switch (name) {
          case 'c': {
            const r = attr(a, 'r');
            col = r ? colOf(r) : col + 1;
            t = attr(a, 't') ?? '';
            const st = attr(a, 's');
            s = st ? Number(st) : 0;
            v = f = null;
            inl = '';
            inCell = !self;
            break;
          }
          case 'v':
          case 'f':
            if (inCell && !self) {
              cap = name === 'v' ? 1 : 2;
              buf = '';
            }
            break;
          case 'is':
            inIs = !self;
            break;
          case 'rPh':
            phonetic = !self;
            break;
          case 't':
            if (inIs && !phonetic && !self) {
              cap = 3;
              buf = '';
            }
            break;
          case 'row': {
            const r = attr(a, 'r');
            row = r ? Number(r) - 1 : row + 1;
            col = -1;
            b.startRow(row);
            break;
          }
          case 'sheetData':
            sendMeta();
            break;
          case 'dimension': {
            const rg = rangeOf(attr(a, 'ref') ?? '');
            if (rg) dims = [rg[2] + 1, rg[3] + 1];
            break;
          }
          case 'sheetFormatPr': {
            const w = Number(attr(a, 'defaultColWidth') ?? NaN);
            const base = Number(attr(a, 'baseColWidth') ?? NaN);
            if (Number.isFinite(w)) defaultWidth = w;
            else if (Number.isFinite(base)) defaultWidth = base + 0.71;
            break;
          }
          case 'col': {
            const min = Number(attr(a, 'min'));
            const max = Number(attr(a, 'max'));
            const w = Number(attr(a, 'width') ?? NaN);
            const hidden = attr(a, 'hidden') === '1' || attr(a, 'hidden') === 'true';
            if (min >= 1 && max >= min && (Number.isFinite(w) || hidden)) cols.push([min - 1, Math.min(max, 16384) - 1, w || 0, hidden ? 1 : 0]);
            break;
          }
          case 'mergeCell': {
            const rg = rangeOf(attr(a, 'ref') ?? '');
            if (rg) merges.push(...rg);
            break;
          }
        }
      },
      text(x) {
        if (cap) buf += x;
      },
      close(name) {
        switch (name) {
          case 'v':
            if (cap === 1) v = buf;
            cap = 0;
            break;
          case 'f':
            if (cap === 2) f = decode(buf);
            cap = 0;
            break;
          case 't':
            if (cap === 3) inl += buf;
            cap = 0;
            break;
          case 'rPh':
            phonetic = false;
            break;
          case 'is':
            inIs = false;
            break;
          case 'c': {
            if (!inCell) break;
            inCell = false;
            if (t === 's') {
              if (v != null) b.cell(col, K_SST, Number(v), null, s, f);
            } else if (t === 'inlineStr') b.cell(col, K_STR, 0, unescapeOoxml(decode(inl)), s, f);
            else if (t === 'str') b.cell(col, K_STR, 0, unescapeOoxml(decode(v ?? '')), s, f);
            else if (t === 'b') b.cell(col, K_BOOL, v === '1' || v === 'true' ? 1 : 0, null, s, f);
            else if (t === 'e') b.cell(col, K_ERR, 0, decode(v ?? '#VALUE!'), s, f);
            else if (t === 'd') b.cell(col, K_STR, 0, v ?? '', s, f);
            else if (v != null && v !== '') b.cell(col, K_NUM, Number(v), null, s, f);
            else if (f) b.cell(col, K_STR, 0, '', s, f);
            break;
          }
          case 'row':
            b.endRow();
            break;
        }
      },
    },
    () => ctrl.signal.aborted || b.full
  );
  if (ctrl.signal.aborted) return;
  sendMeta();
  b.flush();
  if (merges.length) post({ type: 'merges', id, merges });
  post({ type: 'done', id, rows: b.totalRows, cells: b.totalCells, truncated: b.full });
}

// ---------------------------------------------------------------------------------------------
// CSV / TSV (RFC 4180 quoting)

function parseCsv(id: number, src: string, delim: string) {
  const b = new ChunkBuilder(id);
  const d = delim.charCodeAt(0);
  const n = src.length;
  let row = 0;
  let col = 0;
  let i = src.charCodeAt(0) === 0xfeff ? 1 : 0;
  b.startRow(0);
  const push = (s: string) => {
    if (s !== '') b.cell(col, K_STR, 0, s, 0, null);
    col++;
  };
  while (i <= n && !b.full) {
    if (i === n) {
      if (col > 0) push('');
      break;
    }
    let field: string;
    if (src.charCodeAt(i) === 34 /* " */) {
      let j = i + 1;
      let out = '';
      for (;;) {
        const q = src.indexOf('"', j);
        if (q < 0) {
          out += src.slice(j);
          j = n;
          break;
        }
        out += src.slice(j, q);
        if (src.charCodeAt(q + 1) === 34) {
          out += '"';
          j = q + 2;
        } else {
          j = q + 1;
          break;
        }
      }
      field = out;
      i = j;
      // Skip junk between the closing quote and the delimiter.
      while (i < n && src.charCodeAt(i) !== d && src.charCodeAt(i) !== 10 && src.charCodeAt(i) !== 13) i++;
    } else {
      let j = i;
      while (j < n) {
        const c = src.charCodeAt(j);
        if (c === d || c === 10 || c === 13) break;
        j++;
      }
      field = src.slice(i, j);
      i = j;
    }
    push(field);
    const c = src.charCodeAt(i);
    if (c === d) {
      i++;
      continue;
    }
    // End of line (or file).
    if (c === 13 && src.charCodeAt(i + 1) === 10) i += 2;
    else i++;
    b.endRow();
    row++;
    col = 0;
    if (i < n) b.startRow(row);
  }
  b.flush();
  post({ type: 'meta', id, cols: [], defaultWidth: 8.43, dims: null });
  post({ type: 'done', id, rows: b.totalRows, cells: b.totalCells, truncated: b.full });
}

ctx.onmessage = async (ev: MessageEvent<WorkerIn>) => {
  // A dedicated worker only hears its owner (origin is ''); reject anything else defensively.
  if (ev.origin !== '' && ev.origin !== ctx.location.origin) return;
  const m = ev.data;
  try {
    if (m.type === 'open') await openBook(m.url, m.size);
    else if (m.type === 'sheet') await parseSheet(m.id, m.index);
    else if (m.type === 'csv') parseCsv(m.id, m.text, m.delimiter);
  } catch (e) {
    if ((e as Error).name === 'AbortError') return;
    post({ type: 'error', id: 'id' in m ? m.id : undefined, message: (e as Error).message || String(e) });
  }
};
