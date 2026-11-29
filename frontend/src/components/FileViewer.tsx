import { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useReducer, useRef, useState } from 'react';
import { Binary, ExternalLink, FolderSearch, Scan, ZoomIn, ZoomOut } from 'lucide-react';
import { api } from '../api';
import { formatBytes, rawUrl, type MediaKind } from '../utils/media';
import { listZip, ZIP_METHODS, type ZipEntry } from '../utils/zipIndex';

// Spreadsheets bring a worker + grid; fetched only when a workbook opens.
const SheetViewer = lazy(() => import('./SheetViewer'));

/*
 * Viewers for files the text editor can't show. Everything is native: the webview decodes images,
 * audio and video straight from `/api/files/raw` (streamed, HTTP Range, versioned + cached), and the
 * hex view pages bytes in with Range requests and renders only the rows on screen. No dependencies.
 */

const btn =
  'h-6 px-1.5 flex items-center gap-1 rounded text-[11px] text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] cursor-pointer disabled:opacity-40 disabled:cursor-default';

// ---------------------------------------------------------------------------------------------
// Image

const MIN_ZOOM = 0.02;
const MAX_ZOOM = 64;
const clamp = (v: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, v));

/**
 * Zoom/pan image stage. Transforms are CSS-only (GPU composited, no re-layout); the wheel zooms
 * around the cursor, drag pans, double-click toggles fit / 1:1, and `+` `-` `0` `1` work when focused.
 */
export function ImageViewer({
  src,
  onLoad,
  onError,
}: {
  src: string;
  onLoad?: (w: number, h: number) => void;
  onError?: () => void;
}) {
  const stageRef = useRef<HTMLDivElement>(null);
  const [nat, setNat] = useState<{ w: number; h: number } | null>(null);
  const [view, setView] = useState({ s: 1, x: 0, y: 0 });
  /** Follow container resizes until the user zooms or pans. */
  const fitRef = useRef(true);
  const drag = useRef<{ px: number; py: number; x: number; y: number } | null>(null);
  const [dragging, setDragging] = useState(false);

  const fit = useCallback(() => {
    const el = stageRef.current;
    if (!el || !nat || !nat.w || !nat.h) return;
    const pad = 24;
    const s = clamp(Math.min(1, (el.clientWidth - pad * 2) / nat.w, (el.clientHeight - pad * 2) / nat.h), MIN_ZOOM, 1);
    fitRef.current = true;
    setView({ s, x: (el.clientWidth - nat.w * s) / 2, y: (el.clientHeight - nat.h * s) / 2 });
  }, [nat]);

  useLayoutEffect(() => {
    if (fitRef.current) fit();
  }, [fit]);

  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => fitRef.current && fit());
    ro.observe(el);
    return () => ro.disconnect();
  }, [fit]);

  const zoomAt = useCallback((factor: number, px: number, py: number) => {
    fitRef.current = false;
    setView((v) => {
      const s = clamp(v.s * factor, MIN_ZOOM, MAX_ZOOM);
      const k = s / v.s;
      return { s, x: px - (px - v.x) * k, y: py - (py - v.y) * k };
    });
  }, []);

  const zoomCenter = (factor: number) => {
    const el = stageRef.current;
    if (el) zoomAt(factor, el.clientWidth / 2, el.clientHeight / 2);
  };
  const actual = () => zoomCenter(1 / view.s);

  // React registers wheel listeners as passive; zooming needs preventDefault.
  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      const dy = e.deltaMode === 1 ? e.deltaY * 16 : e.deltaMode === 2 ? e.deltaY * 400 : e.deltaY;
      const r = el.getBoundingClientRect();
      zoomAt(Math.exp(-clamp(dy, -200, 200) * 0.002), e.clientX - r.left, e.clientY - r.top);
    };
    el.addEventListener('wheel', onWheel, { passive: false });
    return () => el.removeEventListener('wheel', onWheel);
  }, [zoomAt]);

  const endDrag = () => {
    drag.current = null;
    setDragging(false);
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === '+' || e.key === '=') zoomCenter(1.25);
    else if (e.key === '-' || e.key === '_') zoomCenter(0.8);
    else if (e.key === '0') fit();
    else if (e.key === '1') actual();
    else return;
    e.preventDefault();
  };

  return (
    <div
      ref={stageRef}
      tabIndex={0}
      onKeyDown={onKeyDown}
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        e.currentTarget.setPointerCapture(e.pointerId);
        drag.current = { px: e.clientX, py: e.clientY, x: view.x, y: view.y };
        setDragging(true);
      }}
      onPointerMove={(e) => {
        const d = drag.current;
        if (!d) return;
        fitRef.current = false;
        setView((v) => ({ ...v, x: d.x + e.clientX - d.px, y: d.y + e.clientY - d.py }));
      }}
      onPointerUp={endDrag}
      onPointerCancel={endDrag}
      onDoubleClick={(e) => {
        if (!fitRef.current) return fit();
        const r = e.currentTarget.getBoundingClientRect();
        zoomAt(1 / view.s, e.clientX - r.left, e.clientY - r.top);
      }}
      className={`relative flex-1 min-h-0 overflow-hidden outline-none select-none ${
        dragging ? 'cursor-grabbing' : 'cursor-grab'
      }`}
    >
      {nat && (
        <div
          aria-hidden
          className="absolute left-0 top-0 pointer-events-none"
          style={{
            width: nat.w * view.s,
            height: nat.h * view.s,
            transform: `translate(${view.x}px, ${view.y}px)`,
            backgroundImage:
              'conic-gradient(rgba(128,128,128,.22) 25%, transparent 0 50%, rgba(128,128,128,.22) 0 75%, transparent 0)',
            backgroundSize: '16px 16px',
            boxShadow: '0 0 0 1px var(--divider)',
          }}
        />
      )}
      <img
        src={src}
        alt=""
        decoding="async"
        draggable={false}
        onLoad={(e) => {
          const { naturalWidth: w, naturalHeight: h } = e.currentTarget;
          setNat((p) => (p && p.w === w && p.h === h ? p : { w, h }));
          onLoad?.(w, h);
        }}
        onError={onError}
        className="absolute left-0 top-0 max-w-none pointer-events-none"
        style={{
          visibility: nat ? 'visible' : 'hidden',
          transformOrigin: '0 0',
          transform: `translate(${view.x}px, ${view.y}px) scale(${view.s})`,
          // Crisp pixels when inspecting icons / pixel art up close.
          imageRendering: view.s >= 3 ? 'pixelated' : 'auto',
        }}
      />
      <div
        className="absolute right-3 bottom-3 flex items-center gap-0.5 p-0.5 rounded-md border border-[var(--divider)] bg-[var(--bg-elevated)] shadow-sm cursor-default"
        onPointerDown={(e) => e.stopPropagation()}
        onDoubleClick={(e) => e.stopPropagation()}
      >
        <button className={btn} onClick={() => zoomCenter(0.8)} title="Zoom out (-)">
          <ZoomOut size={13} />
        </button>
        <span className="w-11 text-center text-[11px] tabular-nums text-[var(--text-muted)]">
          {Math.round(view.s * 100)}%
        </span>
        <button className={btn} onClick={() => zoomCenter(1.25)} title="Zoom in (+)">
          <ZoomIn size={13} />
        </button>
        <button className={btn} onClick={fit} title="Fit to view (0)">
          <Scan size={13} />
        </button>
        <button className={btn} onClick={actual} title="Actual size (1)">
          1:1
        </button>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Hex

const ROW_H = 20;
const BPR = 16;
const PAGE = 64 * 1024; // multiple of BPR: a row never spans two pages
const MAX_PAGES = 48; // ~3 MB of bytes kept in memory
/** Browsers cap element height (~33M px); past this the scrollbar maps proportionally. */
const MAX_SCROLL_H = 8_000_000;
const HEX = Array.from({ length: 256 }, (_, i) => i.toString(16).padStart(2, '0'));

export function HexViewer({ path, size, version }: { path: string; size: number; version?: number }) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const [viewH, setViewH] = useState(0);
  const [top, setTop] = useState(0); // content px (unscaled)
  const topRef = useRef(0);
  const expectRef = useRef(-1); // scrollTop we set ourselves
  const pagesRef = useRef(new Map<number, Uint8Array>());
  const inflightRef = useRef(new Map<number, AbortController>());
  const [, bump] = useReducer((n: number) => n + 1, 0);
  const [error, setError] = useState<string | null>(null);
  const [mark, setMark] = useState<number | null>(null);
  const [goto, setGoto] = useState('');

  const rows = Math.ceil(size / BPR);
  const fullH = rows * ROW_H;
  const virtH = Math.min(fullH, MAX_SCROLL_H);
  const maxTop = Math.max(0, fullH - viewH);
  const ratio = virtH > viewH ? maxTop / (virtH - viewH) : 1;
  const geo = useRef({ ratio, maxTop, viewH });
  geo.current = { ratio, maxTop, viewH };

  const scrollToTop = useCallback((t: number) => {
    const el = scrollRef.current;
    if (!el) return;
    const g = geo.current;
    topRef.current = clamp(t, 0, g.maxTop);
    expectRef.current = topRef.current / g.ratio;
    el.scrollTop = expectRef.current;
    setTop(topRef.current);
  }, []);

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setViewH(el.clientHeight));
    ro.observe(el);
    setViewH(el.clientHeight);
    return () => ro.disconnect();
  }, []);

  // New file or new version on disk: drop cached bytes.
  useEffect(() => {
    const inflight = inflightRef.current;
    pagesRef.current.clear();
    setError(null);
    bump();
    return () => {
      inflight.forEach((c) => c.abort());
      inflight.clear();
    };
  }, [path, version]);

  // Huge files scale the scrollbar; take over the wheel so it still moves line by line.
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (geo.current.ratio <= 1.0001 || e.ctrlKey) return;
      e.preventDefault();
      const dy = e.deltaMode === 1 ? e.deltaY * ROW_H : e.deltaMode === 2 ? e.deltaY * geo.current.viewH : e.deltaY;
      scrollToTop(topRef.current + dy);
    };
    el.addEventListener('wheel', onWheel, { passive: false });
    return () => el.removeEventListener('wheel', onWheel);
  }, [scrollToTop]);

  const onScroll = () => {
    const el = scrollRef.current!;
    const st = el.scrollTop;
    if (expectRef.current < 0 || Math.abs(st - expectRef.current) > 1) {
      topRef.current = clamp(st * geo.current.ratio, 0, geo.current.maxTop);
    }
    expectRef.current = -1;
    setTop(topRef.current);
  };

  const first = Math.min(Math.floor(top / ROW_H), Math.max(0, rows - 1));
  const last = Math.min(rows, first + Math.ceil(viewH / ROW_H) + 1);

  // Page in the bytes for the visible rows; abort fetches that scrolled away.
  useEffect(() => {
    if (!size || last <= first) return;
    const p0 = Math.floor((first * BPR) / PAGE);
    const p1 = Math.floor((last * BPR - 1) / PAGE);
    const pages = pagesRef.current;
    const inflight = inflightRef.current;
    inflight.forEach((c, p) => {
      if (p < p0 || p > p1) {
        c.abort();
        inflight.delete(p);
      }
    });
    const url = rawUrl(path, version);
    for (let p = p0; p <= p1; p++) {
      if (pages.has(p) || inflight.has(p)) continue;
      const ctrl = new AbortController();
      inflight.set(p, ctrl);
      const start = p * PAGE;
      const end = Math.min(size, start + PAGE) - 1;
      fetch(url, { headers: { Range: `bytes=${start}-${end}` }, signal: ctrl.signal })
        .then(async (r) => {
          if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
          const all = new Uint8Array(await r.arrayBuffer());
          if (ctrl.signal.aborted) return;
          pages.set(p, r.status === 206 ? all : all.subarray(start, end + 1));
          for (const k of pages.keys()) {
            if (pages.size <= MAX_PAGES) break;
            if (k < p0 || k > p1) pages.delete(k);
          }
          bump();
        })
        .catch((e: Error) => {
          if (e.name !== 'AbortError') setError(e.message);
        })
        .finally(() => {
          if (inflight.get(p) === ctrl) inflight.delete(p);
        });
    }
  }, [path, version, size, first, last]);

  const offDigits = size > 0xffffffff ? 12 : 8;
  const lines = [];
  for (let r = first; r < last; r++) {
    const off = r * BPR;
    const page = pagesRef.current.get(Math.floor(off / PAGE));
    const base = off % PAGE;
    let hex = '';
    let ascii = '';
    for (let i = 0; i < BPR; i++) {
      if (i === 8) hex += ' ';
      if (off + i >= size) {
        hex += '   ';
        continue;
      }
      if (!page) {
        hex += '·· ';
        ascii += ' ';
        continue;
      }
      const b = page[base + i];
      hex += HEX[b] + ' ';
      ascii += b >= 0x20 && b < 0x7f ? String.fromCharCode(b) : '·';
    }
    lines.push(
      <div
        key={r}
        className={`flex gap-5 px-4 whitespace-pre ${mark === r ? 'bg-[var(--bg-hover)]' : ''}`}
        style={{ height: ROW_H, lineHeight: `${ROW_H}px` }}
      >
        <span className="text-[var(--text-dim)] select-none">{off.toString(16).padStart(offDigits, '0')}</span>
        <span className={page ? 'text-[var(--text-primary)]' : 'text-[var(--text-dim)]'}>{hex}</span>
        <span className="text-[var(--text-muted)]">{ascii}</span>
      </div>
    );
  }
  const layerY = top / ratio - (top - first * ROW_H);

  const jump = (e: React.FormEvent) => {
    e.preventDefault();
    const n = parseInt(goto.trim().replace(/^0x/i, ''), 16);
    if (!Number.isFinite(n) || n < 0 || n >= size) return;
    const row = Math.floor(n / BPR);
    setMark(row);
    scrollToTop(row * ROW_H - Math.max(0, viewH / 2 - ROW_H));
  };

  if (!size) {
    return <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">Empty file</div>;
  }

  return (
    <div className="relative flex-1 min-h-0 flex flex-col">
      <div
        ref={scrollRef}
        onScroll={onScroll}
        className="flex-1 min-h-0 overflow-auto font-mono text-[12px] tabular-nums"
      >
        <div className="relative overflow-hidden" style={{ height: virtH }}>
          <div className="absolute left-0 top-0 min-w-full" style={{ transform: `translateY(${layerY}px)` }}>
            {lines}
          </div>
        </div>
      </div>
      <form
        onSubmit={jump}
        className="absolute right-5 top-2 flex items-center gap-1 p-0.5 rounded-md border border-[var(--divider)] bg-[var(--bg-elevated)] shadow-sm"
      >
        <input
          value={goto}
          onChange={(e) => setGoto(e.target.value)}
          placeholder="Go to offset (hex)"
          spellCheck={false}
          className="w-36 h-6 px-2 bg-transparent outline-none font-mono text-[11px] text-[var(--text-primary)] placeholder:text-[var(--text-dim)]"
        />
      </form>
      {error && (
        <div className="absolute left-4 bottom-3 px-2 py-1 rounded bg-[var(--bg-elevated)] border border-[var(--divider)] text-[11px] text-[var(--removed-fg)]">
          {error}
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Format sniffing (header label only)

type Sig = [offset: number, bytes: string | number[], label: string];
const SIGS: Sig[] = [
  [0, [0x89, 0x50, 0x4e, 0x47], 'PNG image'],
  [0, [0xff, 0xd8, 0xff], 'JPEG image'],
  [0, 'GIF8', 'GIF image'],
  [8, 'WEBP', 'WebP image'],
  [8, 'WAVE', 'WAV audio'],
  [8, 'AVI ', 'AVI video'],
  [4, 'ftypavif', 'AVIF image'],
  [4, 'ftypheic', 'HEIC image'],
  [4, 'ftyp', 'MP4 / QuickTime media'],
  [0, [0x1a, 0x45, 0xdf, 0xa3], 'Matroska / WebM media'],
  [0, 'OggS', 'Ogg media'],
  [0, 'fLaC', 'FLAC audio'],
  [0, 'ID3', 'MP3 audio'],
  [0, 'BM', 'BMP image'],
  [0, [0, 0, 1, 0], 'ICO icon'],
  [0, 'II*\0', 'TIFF image'],
  [0, 'MM\0*', 'TIFF image'],
  [0, '8BPS', 'Photoshop document'],
  [0, '%PDF', 'PDF document'],
  [0, [0x50, 0x4b, 0x03, 0x04], 'ZIP archive (or docx / xlsx / jar / apk)'],
  [0, [0x1f, 0x8b], 'gzip archive'],
  [0, [0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c], '7-Zip archive'],
  [0, 'Rar!', 'RAR archive'],
  [0, [0x28, 0xb5, 0x2f, 0xfd], 'Zstandard archive'],
  [0, [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0], 'XZ archive'],
  [0, 'BZh', 'bzip2 archive'],
  [257, 'ustar', 'tar archive'],
  [0, '!<arch>', 'ar archive / static library'],
  [0, [0x7f, 0x45, 0x4c, 0x46], 'ELF executable'],
  [0, 'MZ', 'Windows executable / DLL'],
  [0, [0xcf, 0xfa, 0xed, 0xfe], 'Mach-O binary'],
  [0, [0xca, 0xfe, 0xba, 0xbe], 'Mach-O universal binary / Java class'],
  [0, [0, 0x61, 0x73, 0x6d], 'WebAssembly module'],
  [0, 'SQLite format 3', 'SQLite database'],
  [0, 'PAR1', 'Parquet data'],
  [0, [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1], 'Legacy Office document'],
  [0, 'wOFF', 'WOFF font'],
  [0, 'wOF2', 'WOFF2 font'],
  [0, 'OTTO', 'OpenType font'],
  [0, [0, 1, 0, 0, 0], 'TrueType font'],
  [0, 'DIRC', 'Git index'],
];

function sniff(b: Uint8Array): string | null {
  for (const [off, sig, label] of SIGS) {
    const bytes = typeof sig === 'string' ? Array.from(sig, (c) => c.charCodeAt(0)) : sig;
    if (b.length >= off + bytes.length && bytes.every((v, i) => b[off + i] === v)) return label;
  }
  return null;
}

function useSniff(path: string, size: number, version?: number) {
  const [label, setLabel] = useState<string | null>(null);
  useEffect(() => {
    setLabel(null);
    if (!size) return;
    const ctrl = new AbortController();
    fetch(rawUrl(path, version), { headers: { Range: `bytes=0-${Math.min(size, 512) - 1}` }, signal: ctrl.signal })
      .then((r) => (r.ok ? r.arrayBuffer() : null))
      .then((buf) => buf && setLabel(sniff(new Uint8Array(buf).subarray(0, 512))))
      .catch(() => {});
    return () => ctrl.abort();
  }, [path, size, version]);
  return label;
}

// ---------------------------------------------------------------------------------------------
// Font: loaded through the FontFace API under a throwaway family name, removed on close.

const FONT_SIZES = [12, 16, 20, 28, 40, 56, 72];
const GLYPHS = [
  'ABCDEFGHIJKLMNOPQRSTUVWXYZ',
  'abcdefghijklmnopqrstuvwxyz',
  '0123456789 !?&@#$%*+-=/\\|()[]{}<>.,:;\'"`~^_',
];

function FontViewer({ src, onError }: { src: string; onError: () => void }) {
  const [family, setFamily] = useState<string | null>(null);
  const [text, setText] = useState('The quick brown fox jumps over the lazy dog');
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  useEffect(() => {
    const fam = `vireo-preview-${Math.random().toString(36).slice(2)}`;
    const face = new FontFace(fam, `url("${src}")`);
    let alive = true;
    face
      .load()
      .then((f) => {
        if (!alive) return;
        document.fonts.add(f);
        setFamily(fam);
      })
      .catch(() => alive && onErrorRef.current());
    return () => {
      alive = false;
      document.fonts.delete(face);
    };
  }, [src]);

  if (!family) return <div className="flex-1" />;
  const style = { fontFamily: `"${family}"` };
  return (
    <div className="flex-1 min-h-0 overflow-auto px-8 py-6 bg-[var(--bg-base)]">
      <input
        value={text}
        onChange={(e) => setText(e.target.value)}
        spellCheck={false}
        placeholder="Type to preview"
        className="w-full max-w-3xl mb-6 h-8 px-3 rounded-md border border-[var(--border)] bg-[var(--bg-elevated)] outline-none text-[13px] text-[var(--text-primary)]"
      />
      <div style={style} className="text-[var(--text-primary)]">
        {FONT_SIZES.map((s) => (
          <div key={s} className="flex items-baseline gap-4 py-1">
            <span className="w-8 shrink-0 text-right font-sans text-[10.5px] text-[var(--text-dim)] tabular-nums">{s}</span>
            <span className="whitespace-nowrap" style={{ fontSize: s, lineHeight: 1.25 }}>
              {text || ' '}
            </span>
          </div>
        ))}
        <div className="mt-6 pt-5 border-t border-[var(--divider)] space-y-2 text-[28px] leading-snug break-all">
          {GLYPHS.map((g) => (
            <div key={g}>{g}</div>
          ))}
        </div>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// ZIP-family archives: read only the central directory (end of file) via Range requests.

const ENTRY_H = 24;

function ArchiveViewer({
  path,
  size,
  version,
  onInfo,
  onError,
}: {
  path: string;
  size: number;
  version?: number;
  onInfo: (s: string) => void;
  onError: () => void;
}) {
  const [data, setData] = useState<{ entries: ZipEntry[]; count: number; truncated: boolean } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState('');
  const [scroll, setScroll] = useState(0);
  const [viewH, setViewH] = useState(0);
  const listRef = useRef<HTMLDivElement>(null);
  const cb = useRef({ onInfo, onError });
  cb.current = { onInfo, onError };

  useEffect(() => {
    const ctrl = new AbortController();
    setData(null);
    setError(null);
    listZip(rawUrl(path, version), size, ctrl.signal)
      .then((d) => {
        setData(d);
        const files = d.entries.filter((e) => !e.dir);
        const total = files.reduce((n, e) => n + e.size, 0);
        cb.current.onInfo(`${files.length.toLocaleString()} files · ${formatBytes(total)} unpacked`);
      })
      .catch((e: Error) => {
        if (e.name === 'AbortError') return;
        setError(e.message);
        cb.current.onError();
      });
    return () => ctrl.abort();
  }, [path, size, version]);

  useLayoutEffect(() => {
    const el = listRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setViewH(el.clientHeight));
    ro.observe(el);
    return () => ro.disconnect();
  }, [data]);

  const shown = (() => {
    if (!data) return [];
    const q = filter.trim().toLowerCase();
    return q ? data.entries.filter((e) => e.name.toLowerCase().includes(q)) : data.entries;
  })();

  if (error) return <div className="flex-1 flex items-center justify-center text-xs text-[var(--removed-fg)]">{error}</div>;
  if (!data) return <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">Reading archive…</div>;

  const first = Math.floor(scroll / ENTRY_H);
  const last = Math.min(shown.length, first + Math.ceil(viewH / ENTRY_H) + 1);
  const rows = [];
  for (let i = first; i < last; i++) {
    const e = shown[i];
    const slash = e.name.lastIndexOf('/', e.dir ? e.name.length - 2 : e.name.length);
    rows.push(
      <div key={i} className="flex items-center gap-4 px-4 hover:bg-[var(--bg-hover)]" style={{ height: ENTRY_H }}>
        <span className="flex-1 min-w-0 truncate font-mono text-[12px]" title={e.name}>
          <span className="text-[var(--text-dim)]">{e.name.slice(0, slash + 1)}</span>
          <span className={e.dir ? 'text-[var(--text-muted)]' : 'text-[var(--text-primary)]'}>{e.name.slice(slash + 1)}</span>
        </span>
        <span className="w-20 text-right tabular-nums text-[11px] text-[var(--text-muted)]">{e.dir ? '' : formatBytes(e.size)}</span>
        <span className="w-20 text-right tabular-nums text-[11px] text-[var(--text-dim)]">{e.dir ? '' : formatBytes(e.csize)}</span>
        <span className="w-16 text-right text-[11px] text-[var(--text-dim)]">
          {e.dir ? '' : ZIP_METHODS[e.method] ?? `#${e.method}`}
        </span>
      </div>
    );
  }

  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <div className="flex items-center gap-4 h-8 px-4 border-b border-[var(--divider)] text-[11px] text-[var(--text-dim)] shrink-0">
        <input
          value={filter}
          onChange={(e) => {
            setFilter(e.target.value);
            listRef.current?.scrollTo({ top: 0 });
          }}
          placeholder={`Filter ${data.entries.length.toLocaleString()} entries`}
          spellCheck={false}
          className="flex-1 min-w-0 h-6 bg-transparent outline-none text-[12px] text-[var(--text-primary)] placeholder:text-[var(--text-dim)]"
        />
        {data.truncated && <span>showing first {data.entries.length.toLocaleString()} of {data.count.toLocaleString()}</span>}
        <span className="w-20 text-right">Size</span>
        <span className="w-20 text-right">Packed</span>
        <span className="w-16 text-right">Method</span>
      </div>
      <div ref={listRef} onScroll={(e) => setScroll(e.currentTarget.scrollTop)} className="flex-1 min-h-0 overflow-auto">
        <div className="relative" style={{ height: shown.length * ENTRY_H }}>
          <div className="absolute inset-x-0 top-0" style={{ transform: `translateY(${first * ENTRY_H}px)` }}>
            {rows}
          </div>
        </div>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Shell

const KIND_LABEL: Record<MediaKind, string> = {
  image: 'Image',
  video: 'Video',
  audio: 'Audio',
  pdf: 'PDF document',
  font: 'Font',
  archive: 'Archive',
  sheet: 'Workbook',
};

export default function FileViewer({
  path,
  kind,
  meta,
  onToast,
}: {
  path: string;
  kind: MediaKind | null;
  /** From `readFile`; null while loading (the media element waits for the versioned URL). */
  meta: { size?: number; mtime?: number } | null;
  onToast?: (msg: string, isError?: boolean) => void;
}) {
  const [hex, setHex] = useState(false);
  const [failed, setFailed] = useState(false);
  const [info, setInfo] = useState<string | null>(null);

  const size = meta?.size ?? 0;
  const version = meta?.mtime;
  const showHex = !kind || hex || failed;
  const sniffed = useSniff(path, showHex && meta ? size : 0, version);
  const src = rawUrl(path, version);
  const fail = () => setFailed(true);

  const osOpen = (mode: 'open' | 'reveal') =>
    api.osOpen(path, mode).catch((e: unknown) => onToast?.(e instanceof Error ? e.message : 'Failed to open', true));

  const label = failed
    ? `Can't read this ${kind === 'pdf' ? 'PDF' : kind === 'sheet' ? 'workbook' : kind} here`
    : showHex
    ? sniffed ?? 'Binary file'
    : info ?? KIND_LABEL[kind!];

  return (
    <div className="flex-1 flex flex-col min-h-0">
      <div className="flex items-center justify-between gap-3 h-9 px-3.5 border-b border-[var(--divider)] bg-[var(--bg-sidebar)] shrink-0">
        <div className="flex items-center gap-2 min-w-0">
          <span className="font-mono text-[13px] truncate text-[var(--text-primary)]">{path}</span>
          {meta && (
            <span className="text-[11px] text-[var(--text-dim)] whitespace-nowrap tabular-nums">
              {label} · {formatBytes(size)}
            </span>
          )}
        </div>
        <div className="flex items-center gap-0.5 shrink-0">
          {kind && !failed && (
            <button
              className={`${btn} ${hex ? 'bg-[var(--bg-hover)] text-[var(--text-primary)]' : ''}`}
              onClick={() => setHex((h) => !h)}
              title={hex ? `Show ${kind}` : 'Show bytes'}
            >
              <Binary size={13} />
              Hex
            </button>
          )}
          <button className={btn} onClick={() => osOpen('open')} title="Open with the default app">
            <ExternalLink size={13} />
            Open
          </button>
          <button className={btn} onClick={() => osOpen('reveal')} title="Reveal in file manager">
            <FolderSearch size={13} />
          </button>
        </div>
      </div>
      {!meta ? (
        <div className="flex-1" />
      ) : showHex ? (
        <HexViewer path={path} size={size} version={version} />
      ) : kind === 'image' ? (
        <ImageViewer src={src} onLoad={(w, h) => setInfo(`${w} × ${h}`)} onError={fail} />
      ) : kind === 'pdf' ? (
        // The webview's built-in PDF viewer (search, zoom, page thumbnails, print).
        <iframe src={src} title={path} className="flex-1 min-h-0 w-full border-0 bg-[var(--bg-base)]" />
      ) : kind === 'font' ? (
        <FontViewer src={src} onError={fail} />
      ) : kind === 'sheet' ? (
        <Suspense fallback={<div className="flex-1" />}>
          <SheetViewer path={path} size={size} version={version} onInfo={setInfo} />
        </Suspense>
      ) : kind === 'archive' ? (
        <ArchiveViewer path={path} size={size} version={version} onInfo={setInfo} onError={fail} />
      ) : (
        <div className="flex-1 min-h-0 flex items-center justify-center p-6">
          {kind === 'video' ? (
            <video src={src} controls preload="metadata" onError={fail} className="max-w-full max-h-full rounded" />
          ) : (
            <audio src={src} controls preload="metadata" onError={fail} className="w-full max-w-xl" />
          )}
        </div>
      )}
    </div>
  );
}
