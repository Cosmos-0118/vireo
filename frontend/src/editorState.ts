// Central store for per-file editor state (cursor + selection). One preference key, versioned,
// persisted through prefs.ts so it lands in the backend's atomic prefs file and survives
// restarts. Anything unreadable falls back to "no saved state"; it never throws.

import { setPref } from './prefs';

const KEY = 'vireo-editor-state';
const VERSION = 1;
const MAX_FILES = 200;
const MAX_RANGES = 50;
const SAVE_DEBOUNCE_MS = 400;

export interface SavedSelection {
  /** [anchor, head] pairs, as document offsets. */
  ranges: Array<[number, number]>;
  /** Index into `ranges` of the primary selection. */
  main: number;
}

interface Entry extends SavedSelection {
  /** Last-saved time (ms), used to evict the least recently used files. */
  t: number;
}

interface StateFile {
  v: number;
  files: Record<string, Entry>;
}

const isOffset = (n: unknown): n is number => typeof n === 'number' && Number.isInteger(n) && n >= 0;

function parseEntry(raw: unknown): Entry | null {
  if (!raw || typeof raw !== 'object') return null;
  const e = raw as Record<string, unknown>;
  if (!Array.isArray(e.ranges)) return null;
  const ranges: Array<[number, number]> = [];
  for (const r of e.ranges.slice(0, MAX_RANGES)) {
    if (Array.isArray(r) && r.length === 2 && isOffset(r[0]) && isOffset(r[1])) ranges.push([r[0], r[1]]);
  }
  if (ranges.length === 0) return null;
  const main = isOffset(e.main) && e.main < ranges.length ? e.main : 0;
  const t = typeof e.t === 'number' && Number.isFinite(e.t) ? e.t : 0;
  return { ranges, main, t };
}

/** Per-version upgrade steps; each returns the document in the next version's shape. */
const MIGRATIONS: Record<number, (doc: Record<string, unknown>) => Record<string, unknown>> = {};

/** Parses the stored JSON of any known version; corrupt or unknown data yields an empty state. */
export function parseState(raw: string | null | undefined): StateFile {
  const empty: StateFile = { v: VERSION, files: {} };
  if (!raw) return empty;
  let doc: unknown;
  try {
    doc = JSON.parse(raw);
  } catch {
    return empty;
  }
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return empty;
  let cur = doc as Record<string, unknown>;
  let v = typeof cur.v === 'number' && Number.isInteger(cur.v) && cur.v >= 1 ? cur.v : 0;
  if (v === 0) return empty;
  while (v < VERSION) {
    const step = MIGRATIONS[v];
    if (!step) return empty;
    cur = step(cur);
    v++;
  }
  const files: Record<string, Entry> = {};
  if (cur.files && typeof cur.files === 'object' && !Array.isArray(cur.files)) {
    for (const [k, raw] of Object.entries(cur.files as Record<string, unknown>)) {
      const entry = parseEntry(raw);
      if (entry) files[k] = entry;
    }
  }
  return { v: VERSION, files };
}

/** Keeps only the `MAX_FILES` most recently saved entries. */
export function prune(files: Record<string, Entry>): Record<string, Entry> {
  const keys = Object.keys(files);
  if (keys.length <= MAX_FILES) return files;
  keys.sort((a, b) => files[b].t - files[a].t);
  const out: Record<string, Entry> = {};
  for (const k of keys.slice(0, MAX_FILES)) out[k] = files[k];
  return out;
}

/** Clamps a saved selection to a document of `docLength` (the file may have changed on disk). */
export function clampSelection(sel: SavedSelection, docLength: number): SavedSelection {
  const c = (n: number) => Math.min(n, docLength);
  return { ranges: sel.ranges.map(([a, h]) => [c(a), c(h)] as [number, number]), main: sel.main };
}

const fileKey = (workspace: string, path: string) => `${workspace}\u0000${path}`;

let state: StateFile | null = null;
let saveTimer: number | null = null;

function current(): StateFile {
  if (!state) {
    let raw: string | null = null;
    try {
      raw = localStorage.getItem(KEY);
    } catch {
      // storage unavailable: start empty
    }
    state = parseState(raw);
  }
  return state;
}

export function flushEditorState(): void {
  if (saveTimer !== null) {
    window.clearTimeout(saveTimer);
    saveTimer = null;
  }
  if (!state) return;
  state.files = prune(state.files);
  setPref(KEY, JSON.stringify(state));
}

if (typeof window !== 'undefined') {
  window.addEventListener('pagehide', flushEditorState);
}

/** The last saved selection for a file, clamped to the current document length. */
export function loadSelection(workspace: string, path: string, docLength: number): SavedSelection | null {
  const e = current().files[fileKey(workspace, path)];
  return e ? clampSelection(e, docLength) : null;
}

export function saveSelection(workspace: string, path: string, sel: SavedSelection): void {
  const s = current();
  s.files[fileKey(workspace, path)] = {
    ranges: sel.ranges.slice(0, MAX_RANGES),
    main: sel.main < sel.ranges.length ? sel.main : 0,
    t: Date.now(),
  };
  if (saveTimer !== null) window.clearTimeout(saveTimer);
  saveTimer = window.setTimeout(flushEditorState, SAVE_DEBOUNCE_MS);
}
