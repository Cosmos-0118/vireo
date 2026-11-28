import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { diffLines } from 'diff';
import {
  AlertTriangle,
  Check,
  ChevronDown,
  ChevronUp,
  FileCode,
  GitMerge,
  Layers,
  Loader2,
  Pencil,
  Redo2,
  RotateCcw,
  Save,
  Trash2,
  Undo2,
  WandSparkles,
} from 'lucide-react';
import { api } from '../api';
import type { ConflictContext, ConflictDetail, ConflictKind } from '../types';
import {
  buildResult,
  detectEol,
  parseConflicts,
  resolutionText,
  simpleResolution,
  splitLinesKeepEol,
  whitespaceOnly,
  type ConflictBlock,
  type Resolution,
  type ResolutionKind,
  type Segment,
} from '../utils/conflictMarkers';
import { wordDiffRanges, type CharRange } from '../utils/wordDiff';

interface MergeEditorProps {
  path: string;
  /** Bumps on any file-system change; the editor re-reads the file when it has no pending edits. */
  fsVersion: number;
  /** All currently conflicted paths, for "next file" after resolving. */
  conflictedPaths: string[];
  onOpenMerge: (path: string) => void;
  onOpenFile: (path: string) => void;
  onRefreshGit: () => Promise<void>;
  onToast: (msg: string, isError?: boolean) => void;
  /** The file is resolved and staged and no other conflicted file is left to open. */
  onDone: (path: string) => void;
  markSelfWrite?: (path: string) => void;
}

type Resolutions = Record<number, Resolution>;

const CONTEXT_LINES = 3;

const KIND_TEXT: Record<ConflictKind, string> = {
  both_modified: 'Changed on both sides',
  both_added: 'Added on both sides with different content',
  deleted_by_us: 'Deleted on Current, changed on Incoming',
  deleted_by_them: 'Changed on Current, deleted on Incoming',
  added_by_us: 'Added only on Current (usually a rename conflict)',
  added_by_them: 'Added only on Incoming (usually a rename conflict)',
  both_deleted: 'Deleted on both sides (usually a rename conflict)',
  none: 'No longer conflicted',
};

const RESOLUTION_TEXT: Record<ResolutionKind, string> = {
  current: 'Accepted Current',
  incoming: 'Accepted Incoming',
  both: 'Accepted both (Current first)',
  'both-reverse': 'Accepted both (Incoming first)',
  base: 'Reverted to Base',
  none: 'Removed both sides',
  custom: 'Edited manually',
};

const SIDE_STYLE = {
  current: {
    text: 'text-sky-400',
    line: 'bg-sky-500/10',
    word: 'bg-sky-400/30 rounded-[2px]',
    border: 'border-sky-500/40',
    chip: 'bg-sky-500/15 text-sky-300 border-sky-500/30',
  },
  incoming: {
    text: 'text-violet-400',
    line: 'bg-violet-500/10',
    word: 'bg-violet-400/30 rounded-[2px]',
    border: 'border-violet-500/40',
    chip: 'bg-violet-500/15 text-violet-300 border-violet-500/30',
  },
  base: {
    text: 'text-amber-400',
    line: '',
    word: '',
    border: 'border-amber-500/40',
    chip: 'bg-amber-500/15 text-amber-300 border-amber-500/30',
  },
} as const;

interface DiffLine {
  text: string;
  changed: boolean;
  ranges: CharRange[];
}

/** Lines of each side, marking lines that differ from the other side and the changed words in them. */
function sideDiff(current: string, incoming: string): { current: DiffLine[]; incoming: DiffLine[] } {
  const cur: DiffLine[] = [];
  const inc: DiffLine[] = [];
  const parts = diffLines(current, incoming);
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    const lines = splitLinesKeepEol(p.value).map((t) => t.replace(/\r?\n$/, ''));
    if (!p.added && !p.removed) {
      for (const t of lines) {
        cur.push({ text: t, changed: false, ranges: [] });
        inc.push({ text: t, changed: false, ranges: [] });
      }
      continue;
    }
    const next = parts[i + 1];
    if (p.removed && next?.added) {
      const added = splitLinesKeepEol(next.value).map((t) => t.replace(/\r?\n$/, ''));
      const n = Math.max(lines.length, added.length);
      for (let k = 0; k < n; k++) {
        const a = lines[k];
        const b = added[k];
        const r = a !== undefined && b !== undefined ? wordDiffRanges(a, b) : { left: [], right: [] };
        if (a !== undefined) cur.push({ text: a, changed: true, ranges: r.left });
        if (b !== undefined) inc.push({ text: b, changed: true, ranges: r.right });
      }
      i++;
      continue;
    }
    const target = p.removed ? cur : inc;
    for (const t of lines) target.push({ text: t, changed: true, ranges: [] });
  }
  return { current: cur, incoming: inc };
}

function plainLines(text: string): DiffLine[] {
  return splitLinesKeepEol(text).map((t) => ({ text: t.replace(/\r?\n$/, ''), changed: false, ranges: [] }));
}

const LineText: React.FC<{ line: DiffLine; wordClass: string }> = ({ line, wordClass }) => {
  if (!line.ranges.length) return <>{line.text || ' '}</>;
  const out: React.ReactNode[] = [];
  let pos = 0;
  line.ranges.forEach((r, k) => {
    if (r.from > pos) out.push(line.text.slice(pos, r.from));
    out.push(
      <span key={k} className={wordClass}>
        {line.text.slice(r.from, r.to)}
      </span>
    );
    pos = r.to;
  });
  if (pos < line.text.length) out.push(line.text.slice(pos));
  return <>{out}</>;
};

const CodeLines: React.FC<{ lines: DiffLine[]; side: keyof typeof SIDE_STYLE; empty?: string }> = ({
  lines,
  side,
  empty = 'Nothing on this side',
}) => {
  const st = SIDE_STYLE[side];
  if (!lines.length) {
    return <div className="px-3 py-1.5 text-[11.5px] italic text-[var(--text-dim)]">{empty}</div>;
  }
  return (
    <pre className="m-0 py-1 font-mono text-[12px] leading-[19px] overflow-x-auto">
      {lines.map((l, i) => (
        <div key={i} className={`px-3 whitespace-pre ${l.changed ? st.line : ''}`}>
          <LineText line={l} wordClass={st.word} />
        </div>
      ))}
    </pre>
  );
};

const SideHeader: React.FC<{ side: 'current' | 'incoming' | 'base'; label: string; title?: string }> = ({
  side,
  label,
  title,
}) => {
  const name = side === 'current' ? 'Current' : side === 'incoming' ? 'Incoming' : 'Base';
  return (
    <div
      title={title}
      className={`px-3 py-1 text-[10.5px] font-semibold uppercase tracking-wide border-b border-[var(--border)]/60 truncate ${SIDE_STYLE[side].text}`}
    >
      {name}
      {label && <span className="ml-1.5 normal-case font-normal tracking-normal text-[var(--text-muted)]">{label}</span>}
    </div>
  );
};

const Btn: React.FC<
  React.ButtonHTMLAttributes<HTMLButtonElement> & { tone?: 'primary' | 'danger' | 'current' | 'incoming' }
> = ({ tone, className = '', children, ...rest }) => {
  const toneCls =
    tone === 'primary'
      ? 'bg-[var(--accent)] text-[var(--accent-fg)] border-transparent hover:brightness-110'
      : tone === 'danger'
      ? 'border-[var(--border)] text-[var(--removed-fg)] hover:bg-[var(--bg-hover)]'
      : tone === 'current'
      ? 'border-sky-500/40 text-sky-300 hover:bg-sky-500/15'
      : tone === 'incoming'
      ? 'border-violet-500/40 text-violet-300 hover:bg-violet-500/15'
      : 'border-[var(--border)] text-[var(--text-primary)] hover:bg-[var(--bg-hover)]';
  return (
    <button
      {...rest}
      className={`inline-flex items-center gap-1 h-[24px] px-2 text-[11.5px] font-medium rounded border whitespace-nowrap cursor-pointer disabled:opacity-40 disabled:cursor-not-allowed ${toneCls} ${className}`}
    >
      {children}
    </button>
  );
};

function sideTitle(ctx: ConflictContext, side: 'current' | 'incoming'): string {
  const s = ctx[side];
  return [s.role, s.detail && `“${s.detail}”`].filter(Boolean).join('\n');
}

/** Collapsible unchanged text between conflicts. */
const TextSegment: React.FC<{
  text: string;
  line: number;
  position: 'first' | 'middle' | 'last' | 'only';
}> = ({ text, line, position }) => {
  const [open, setOpen] = useState(false);
  const lines = useMemo(() => splitLinesKeepEol(text).map((t) => t.replace(/\r?\n$/, '')), [text]);
  const showHead = position === 'middle' || position === 'last';
  const showTail = position === 'middle' || position === 'first';
  const head = showHead ? CONTEXT_LINES : 0;
  const tail = showTail ? CONTEXT_LINES : 0;
  const collapsible = position !== 'only' && lines.length > head + tail + 2;
  const row = (t: string, n: number) => (
    <div key={n} className="flex whitespace-pre">
      <span className="w-12 shrink-0 pr-3 text-right select-none text-[var(--text-dim)]">{n}</span>
      <span>{t || ' '}</span>
    </div>
  );
  if (!collapsible || open) {
    return (
      <pre className="m-0 font-mono text-[12px] leading-[19px] text-[var(--text-muted)] overflow-x-auto">
        {lines.map((t, i) => row(t, line + i))}
      </pre>
    );
  }
  const hidden = lines.length - head - tail;
  return (
    <pre className="m-0 font-mono text-[12px] leading-[19px] text-[var(--text-muted)] overflow-x-auto">
      {lines.slice(0, head).map((t, i) => row(t, line + i))}
      <button
        onClick={() => setOpen(true)}
        className="w-full text-left pl-12 py-0.5 text-[11px] font-sans text-[var(--text-dim)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)] cursor-pointer"
      >
        ⋯ {hidden} unchanged line{hidden === 1 ? '' : 's'}
      </button>
      {lines.slice(lines.length - tail).map((t, i) => row(t, line + lines.length - tail + i))}
    </pre>
  );
};

interface BlockProps {
  block: ConflictBlock;
  total: number;
  ctx: ConflictContext;
  resolution: Resolution | undefined;
  active: boolean;
  showBase: boolean;
  eol: string;
  onResolve: (r: Resolution | null) => void;
  onFocus: () => void;
}

const ConflictBlockView = React.forwardRef<HTMLDivElement, BlockProps>(
  ({ block, total, ctx, resolution, active, showBase, eol, onResolve, onFocus }, ref) => {
    const [editing, setEditing] = useState<string | null>(null);
    const diff = useMemo(() => sideDiff(block.current, block.incoming), [block.current, block.incoming]);
    const simple = simpleResolution(block);
    const wsOnly = whitespaceOnly(block);
    const pick = (kind: Exclude<ResolutionKind, 'custom'>) =>
      onResolve({ kind, text: resolutionText(block, kind, eol) });
    const withBase = showBase && block.base !== null;
    const curLabel = ctx.current.label || block.currentLabel;
    const incLabel = ctx.incoming.label || block.incomingLabel;

    return (
      <div
        ref={ref}
        onMouseDown={onFocus}
        className={`my-2 mx-3 rounded-md border overflow-hidden ${
          active ? 'border-[var(--accent)] shadow-[0_0_0_1px_var(--accent)]' : 'border-[var(--border)]'
        }`}
      >
        <div className="flex flex-wrap items-center gap-1.5 px-2.5 py-1.5 bg-[var(--bg-elevated)] border-b border-[var(--border)]">
          <span className="text-[11.5px] font-semibold text-[var(--text-primary)]">
            Conflict {block.index + 1} of {total}
          </span>
          <span className="text-[11px] text-[var(--text-dim)]">line {block.line}</span>
          {resolution ? (
            <span className="inline-flex items-center gap-1 text-[11px] text-[var(--added-fg)]">
              <Check size={12} /> {RESOLUTION_TEXT[resolution.kind]}
            </span>
          ) : (
            <>
              {block.current === block.incoming && (
                <span className="px-1.5 rounded text-[10.5px] border border-[var(--border)] text-[var(--text-muted)]">
                  identical
                </span>
              )}
              {wsOnly && (
                <span
                  className="px-1.5 rounded text-[10.5px] border border-[var(--border)] text-[var(--text-muted)]"
                  title="The two sides differ only in whitespace"
                >
                  whitespace only
                </span>
              )}
              {simple && block.current !== block.incoming && (
                <span
                  className="px-1.5 rounded text-[10.5px] border border-[var(--border)] text-[var(--text-muted)]"
                  title="Only one side changed this relative to the base"
                >
                  only {simple === 'current' ? 'Current' : 'Incoming'} changed
                </span>
              )}
            </>
          )}
          <div className="flex-1" />
          {resolution ? (
            <>
              <Btn onClick={() => setEditing(resolution.text)} title="Edit the result by hand">
                <Pencil size={11} /> Edit
              </Btn>
              <Btn onClick={() => onResolve(null)} title="Put this conflict back">
                <Undo2 size={11} /> Reset
              </Btn>
            </>
          ) : (
            <>
              <Btn tone="current" onClick={() => pick('current')} title={`Keep ${curLabel}\n${sideTitle(ctx, 'current')}`}>
                Accept Current
              </Btn>
              <Btn tone="incoming" onClick={() => pick('incoming')} title={`Keep ${incLabel}\n${sideTitle(ctx, 'incoming')}`}>
                Accept Incoming
              </Btn>
              <Btn onClick={() => pick('both')} title="Current, then Incoming">
                Both
              </Btn>
              <Btn onClick={() => pick('both-reverse')} title="Incoming, then Current">
                Both ↕
              </Btn>
              {block.base !== null && (
                <Btn onClick={() => pick('base')} title="Drop both changes and keep the common ancestor">
                  Base
                </Btn>
              )}
              <Btn onClick={() => pick('none')} title="Remove both sides">
                <Trash2 size={11} />
              </Btn>
              <Btn
                onClick={() => setEditing(resolutionText(block, 'both', eol))}
                title="Write the result by hand (starts from both sides)"
              >
                <Pencil size={11} />
              </Btn>
            </>
          )}
        </div>

        {editing !== null ? (
          <div className="p-2 bg-[var(--bg-base)]">
            <textarea
              autoFocus
              value={editing}
              onChange={(e) => setEditing(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) {
                  e.preventDefault();
                  onResolve({ kind: 'custom', text: editing });
                  setEditing(null);
                } else if (e.key === 'Escape') {
                  setEditing(null);
                }
              }}
              spellCheck={false}
              rows={Math.min(24, Math.max(4, editing.split('\n').length + 1))}
              className="w-full font-mono text-[12px] leading-[19px] p-2 rounded border border-[var(--border)] bg-[var(--bg-input)] text-[var(--text-primary)] outline-none focus:border-[var(--accent)] resize-y"
            />
            <div className="flex justify-end gap-1.5 mt-1.5">
              <span className="mr-auto text-[11px] text-[var(--text-dim)] self-center">⌘/Ctrl+Enter to apply, Esc to cancel</span>
              <Btn onClick={() => setEditing(null)}>Cancel</Btn>
              <Btn
                tone="primary"
                onClick={() => {
                  onResolve({ kind: 'custom', text: editing });
                  setEditing(null);
                }}
              >
                Apply
              </Btn>
            </div>
          </div>
        ) : resolution ? (
          <div className="bg-[var(--added-bg)]/40">
            <CodeLines lines={plainLines(resolution.text)} side="base" empty="Removed (empty result)" />
          </div>
        ) : (
          <div className={`grid ${withBase ? 'grid-cols-3' : 'grid-cols-2'} divide-x divide-[var(--border)]`}>
            <div className="min-w-0">
              <SideHeader side="current" label={curLabel} title={sideTitle(ctx, 'current')} />
              <CodeLines lines={diff.current} side="current" />
            </div>
            {withBase && (
              <div className="min-w-0">
                <SideHeader side="base" label={block.baseLabel} title="Common ancestor of both sides" />
                <CodeLines lines={plainLines(block.base ?? '')} side="base" />
              </div>
            )}
            <div className="min-w-0">
              <SideHeader side="incoming" label={incLabel} title={sideTitle(ctx, 'incoming')} />
              <CodeLines lines={diff.incoming} side="incoming" />
            </div>
          </div>
        )}
      </div>
    );
  }
);
ConflictBlockView.displayName = 'ConflictBlockView';

export const MergeEditor: React.FC<MergeEditorProps> = ({
  path,
  fsVersion,
  conflictedPaths,
  onOpenMerge,
  onOpenFile,
  onRefreshGit,
  onToast,
  onDone,
  markSelfWrite,
}) => {
  const [detail, setDetail] = useState<ConflictDetail | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [history, setHistory] = useState<Resolutions[]>([{}]);
  const [cursor, setCursor] = useState(0);
  const [active, setActive] = useState(0);
  const [showBase, setShowBase] = useState(true);
  const [diskChanged, setDiskChanged] = useState(false);
  const [confirm, setConfirm] = useState<null | { kind: 'force'; left: number } | { kind: 'restart'; style: 'merge' | 'diff3' }>(
    null
  );
  const blockRefs = useRef<Array<HTMLDivElement | null>>([]);
  const rootRef = useRef<HTMLDivElement>(null);

  const resolutions = history[cursor];
  const dirty = cursor > 0;
  const dirtyRef = useRef(dirty);
  dirtyRef.current = dirty;
  const workingRef = useRef<string | null | undefined>(undefined);

  const resetEdits = () => {
    setHistory([{}]);
    setCursor(0);
    setActive(0);
    setConfirm(null);
    setDiskChanged(false);
  };

  const load = useCallback(
    async (force = false) => {
      try {
        const d = await api.gitConflict(path);
        setError(null);
        if (!force && dirtyRef.current) {
          if (d.working !== workingRef.current) setDiskChanged(true);
          return;
        }
        if (d.working !== workingRef.current || force) {
          workingRef.current = d.working;
          setDetail(d);
          resetEdits();
        } else {
          setDetail(d);
        }
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      }
    },
    [path]
  );

  useEffect(() => {
    workingRef.current = undefined;
    setDetail(null);
    void load(true);
  }, [path, load]);

  useEffect(() => {
    if (fsVersion) void load(false);
    // Only re-read on file-system changes after the first load.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [fsVersion]);

  const segments: Segment[] = useMemo(() => parseConflicts(detail?.working ?? ''), [detail?.working]);
  const blocks = useMemo(
    () => segments.flatMap((s) => (s.kind === 'conflict' ? [s.block] : [])),
    [segments]
  );
  const eol = useMemo(() => detectEol(detail?.working ?? ''), [detail?.working]);
  const resolvedCount = blocks.filter((b) => resolutions[b.index]).length;
  const unresolved = blocks.length - resolvedCount;
  const hasBaseInMarkers = blocks.some((b) => b.base !== null);
  const simpleCount = blocks.filter((b) => !resolutions[b.index] && simpleResolution(b)).length;

  const push = (next: Resolutions) => {
    setHistory((h) => [...h.slice(0, cursor + 1), next]);
    setCursor((c) => c + 1);
  };

  const resolveBlock = (index: number, r: Resolution | null) => {
    const next = { ...resolutions };
    if (r) next[index] = r;
    else delete next[index];
    push(next);
    if (r) {
      // Move on to the next unresolved conflict, like a reviewer would.
      const after = blocks.find((b) => b.index > index && !next[b.index]) ?? blocks.find((b) => !next[b.index]);
      if (after) goTo(after.index);
    }
  };

  const resolveAll = (kind: 'current' | 'incoming' | 'simple') => {
    const next = { ...resolutions };
    let n = 0;
    for (const b of blocks) {
      if (next[b.index]) continue;
      const k = kind === 'simple' ? simpleResolution(b) : kind;
      if (!k) continue;
      next[b.index] = { kind: k, text: resolutionText(b, k, eol) };
      n++;
    }
    if (n) push(next);
    onToast(n ? `Resolved ${n} conflict${n === 1 ? '' : 's'}` : 'Nothing to resolve automatically');
  };

  const goTo = (i: number) => {
    if (!blocks.length) return;
    const idx = (i + blocks.length) % blocks.length;
    setActive(idx);
    requestAnimationFrame(() => blockRefs.current[idx]?.scrollIntoView({ block: 'center', behavior: 'smooth' }));
  };
  const goNextUnresolved = (dir: 1 | -1) => {
    if (!blocks.length) return;
    for (let k = 1; k <= blocks.length; k++) {
      const idx = (active + dir * k + blocks.length * 2) % blocks.length;
      if (!resolutions[idx]) return goTo(idx);
    }
    goTo(active + dir);
  };

  const undo = () => cursor > 0 && setCursor(cursor - 1);
  const redo = () => cursor < history.length - 1 && setCursor(cursor + 1);

  const run = async (fn: () => Promise<void>) => {
    setBusy(true);
    try {
      await fn();
    } catch (e) {
      onToast(e instanceof Error ? e.message : String(e), true);
    } finally {
      setBusy(false);
    }
  };

  const afterResolved = async () => {
    await onRefreshGit();
    const next = conflictedPaths.find((p) => p !== path);
    if (next) {
      onToast(`Resolved ${path}. Next: ${next}`);
      onOpenMerge(next);
    } else {
      onToast(`Resolved ${path}. No conflicts left`);
      onDone(path);
    }
  };

  const save = () =>
    run(async () => {
      markSelfWrite?.(path);
      const res = await api.gitResolveConflict(path, 'save', { content: buildResult(segments, resolutions) });
      if (!res.ok) throw new Error(res.stderr || 'Save failed');
      await load(true);
      onToast(`Saved ${path}`);
    });

  const markResolved = (force = false) =>
    run(async () => {
      const content = detail?.working != null && dirty ? buildResult(segments, resolutions) : undefined;
      if (content !== undefined) markSelfWrite?.(path);
      if (!force && unresolved > 0) {
        setConfirm({ kind: 'force', left: unresolved });
        return;
      }
      const res = await api.gitResolveConflict(path, 'mark', { content, force });
      if (!res.ok) {
        if (/conflict marker/.test(res.stderr)) {
          if (content !== undefined) await load(true);
          setConfirm({ kind: 'force', left: Math.max(unresolved, 1) });
          return;
        }
        throw new Error(res.stderr || 'Could not mark as resolved');
      }
      setConfirm(null);
      await afterResolved();
    });

  const wholeFile = (action: 'current' | 'incoming' | 'delete') =>
    run(async () => {
      markSelfWrite?.(path);
      const res = await api.gitResolveConflict(path, action);
      if (!res.ok) throw new Error(res.stderr || 'Could not resolve');
      await afterResolved();
    });

  const restart = (style: 'merge' | 'diff3') =>
    run(async () => {
      markSelfWrite?.(path);
      const res = await api.gitResolveConflict(path, 'restart', { style });
      if (!res.ok) throw new Error(res.stderr || 'Could not re-create the conflict');
      setConfirm(null);
      await load(true);
      onToast(style === 'diff3' ? 'Conflict re-created with the base version' : 'Conflict re-created');
    });

  // Keyboard: Alt+↑/↓ conflicts, ⌘Z/⇧⌘Z undo/redo, ⌘S save (outside text fields).
  useEffect(() => {
    const el = rootRef.current;
    if (!el) return;
    const onKey = (e: KeyboardEvent) => {
      const t = e.target as HTMLElement;
      if (t.tagName === 'TEXTAREA' || t.tagName === 'INPUT') return;
      const mod = e.metaKey || e.ctrlKey;
      if (e.altKey && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
        e.preventDefault();
        goNextUnresolved(e.key === 'ArrowDown' ? 1 : -1);
      } else if (mod && e.key.toLowerCase() === 'z') {
        e.preventDefault();
        if (e.shiftKey) redo();
        else undo();
      } else if (mod && e.key.toLowerCase() === 's') {
        e.preventDefault();
        if (dirty) void save();
      }
    };
    el.addEventListener('keydown', onKey);
    return () => el.removeEventListener('keydown', onKey);
  });

  if (error) {
    return <div className="flex-1 flex items-center justify-center text-[12.5px] text-[var(--removed-fg)] p-6">{error}</div>;
  }
  if (!detail) {
    return (
      <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)] gap-2">
        <Loader2 size={14} className="animate-spin" /> Loading conflict…
      </div>
    );
  }

  const ctx = detail.context;
  const inline = !detail.binary && detail.working !== null && detail.kind !== 'none';
  const legend = (side: 'current' | 'incoming') => (
    <div className="flex items-center gap-1.5 min-w-0" title={sideTitle(ctx, side)}>
      <span className={`px-1.5 py-px rounded border text-[10.5px] font-semibold uppercase tracking-wide ${SIDE_STYLE[side].chip}`}>
        {side === 'current' ? 'Current' : 'Incoming'}
      </span>
      <span className="font-medium text-[var(--text-primary)] truncate">{ctx[side].label || '—'}</span>
      <span className="text-[var(--text-dim)] truncate">{ctx[side].role}</span>
    </div>
  );

  return (
    <div ref={rootRef} tabIndex={-1} className="flex-1 flex flex-col min-h-0 outline-none bg-[var(--bg-base)]">
      {/* Header */}
      <div className="shrink-0 border-b border-[var(--border)] bg-[var(--bg-panel)]">
        <div className="flex flex-wrap items-center gap-1.5 px-3 py-2">
          <GitMerge size={15} className="text-amber-400 shrink-0" />
          <span className="text-[13px] font-semibold text-[var(--text-primary)] truncate" title={path}>
            {path}
          </span>
          <span className="text-[11.5px] text-[var(--text-dim)]">
            {ctx.state ? `${ctx.state} conflict` : 'conflict'}
            {ctx.step ? ` · step ${ctx.step[0]} of ${ctx.step[1]}` : ''}
          </span>
          {inline && blocks.length > 0 && (
            <span
              className={`ml-1 px-1.5 py-px rounded-full text-[10.5px] tabular-nums ${
                unresolved ? 'bg-amber-500/15 text-amber-300' : 'bg-[var(--added-bg)] text-[var(--added-fg)]'
              }`}
            >
              {resolvedCount} of {blocks.length} resolved
            </span>
          )}
          <div className="flex-1" />
          {inline && blocks.length > 0 && (
            <>
              <Btn onClick={() => goNextUnresolved(-1)} title="Previous unresolved conflict (Alt+↑)">
                <ChevronUp size={12} />
              </Btn>
              <Btn onClick={() => goNextUnresolved(1)} title="Next unresolved conflict (Alt+↓)">
                <ChevronDown size={12} />
              </Btn>
              <Btn onClick={undo} disabled={cursor === 0} title="Undo (⌘/Ctrl+Z)">
                <Undo2 size={12} />
              </Btn>
              <Btn onClick={redo} disabled={cursor >= history.length - 1} title="Redo (⇧⌘/Ctrl+Shift+Z)">
                <Redo2 size={12} />
              </Btn>
              <Btn
                onClick={() => resolveAll('simple')}
                disabled={!simpleCount}
                title="Resolve conflicts where both sides are identical or only one side changed relative to the base"
              >
                <WandSparkles size={12} /> Resolve simple{simpleCount ? ` (${simpleCount})` : ''}
              </Btn>
              <Btn tone="current" onClick={() => resolveAll('current')} disabled={!unresolved} title="Accept Current for every remaining conflict">
                All Current
              </Btn>
              <Btn tone="incoming" onClick={() => resolveAll('incoming')} disabled={!unresolved} title="Accept Incoming for every remaining conflict">
                All Incoming
              </Btn>
              {detail.base !== null && (
                hasBaseInMarkers ? (
                  <Btn onClick={() => setShowBase((v) => !v)} title="Show or hide the common ancestor column">
                    <Layers size={12} /> {showBase ? 'Hide base' : 'Show base'}
                  </Btn>
                ) : (
                  <Btn
                    onClick={() => setConfirm({ kind: 'restart', style: 'diff3' })}
                    title="Re-create the conflict markers with the common ancestor (diff3) so you can see what each side changed"
                  >
                    <Layers size={12} /> Show base
                  </Btn>
                )
              )}
            </>
          )}
          <Btn onClick={() => onOpenFile(path)} title="Open in the code editor">
            <FileCode size={12} /> Open file
          </Btn>
          {inline && (
            <>
              <Btn onClick={() => setConfirm({ kind: 'restart', style: hasBaseInMarkers ? 'diff3' : 'merge' })} title="Discard edits in this file and re-create the original conflict">
                <RotateCcw size={12} />
              </Btn>
              <Btn onClick={() => void save()} disabled={!dirty || busy} title="Write the result without staging (⌘/Ctrl+S)">
                <Save size={12} /> Save
              </Btn>
              <Btn
                tone="primary"
                onClick={() => void markResolved(false)}
                disabled={busy}
                title={unresolved ? `${unresolved} conflict(s) left in this file` : 'Save and stage this file as resolved'}
              >
                {busy ? <Loader2 size={12} className="animate-spin" /> : <Check size={12} />} Mark as resolved
              </Btn>
            </>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-x-5 gap-y-1 px-3 pb-2 text-[11.5px]">
          {legend('current')}
          {legend('incoming')}
        </div>
        {ctx.state === 'rebase' && (
          <div className="mx-3 mb-2 px-2 py-1 rounded border border-amber-500/30 bg-amber-500/10 text-[11.5px] text-amber-200">
            Rebase: <b>Current</b> is the branch you are rebasing onto, and <b>Incoming</b> is your own commit.
            Git calls these "ours" and "theirs", the reverse of a merge.
          </div>
        )}
        {diskChanged && (
          <div className="mx-3 mb-2 px-2 py-1 rounded border border-amber-500/30 bg-amber-500/10 text-[11.5px] text-amber-200 flex items-center gap-2">
            <AlertTriangle size={12} /> This file changed on disk while you were resolving it.
            <Btn onClick={() => void load(true)}>Reload (drops your choices)</Btn>
          </div>
        )}
        {confirm && (
          <div className="mx-3 mb-2 px-2 py-1.5 rounded border border-[var(--border)] bg-[var(--bg-elevated)] text-[12px] flex flex-wrap items-center gap-2">
            <AlertTriangle size={13} className="text-amber-400" />
            {confirm.kind === 'force' ? (
              <>
                <span>
                  {confirm.left} conflict{confirm.left === 1 ? ' is' : 's are'} still unresolved. Staging now commits the
                  conflict markers.
                </span>
                <div className="flex-1" />
                <Btn onClick={() => setConfirm(null)}>Keep resolving</Btn>
                <Btn tone="danger" onClick={() => void markResolved(true)}>
                  Stage with markers
                </Btn>
              </>
            ) : (
              <>
                <span>
                  {confirm.style === 'diff3'
                    ? 'Re-create this file’s conflict markers with the base version? '
                    : 'Re-create this file’s original conflict? '}
                  Any edits made to {path} since the conflict started are lost.
                </span>
                <div className="flex-1" />
                <Btn onClick={() => setConfirm(null)}>Cancel</Btn>
                <Btn tone="danger" onClick={() => void restart(confirm.style)}>
                  Re-create
                </Btn>
              </>
            )}
          </div>
        )}
      </div>

      {/* Body */}
      <div className="flex-1 overflow-y-auto py-2">
        {!inline ? (
          <WholeFileChoice detail={detail} busy={busy} onPick={wholeFile} onMark={() => void markResolved(true)} onDone={() => onDone(path)} />
        ) : blocks.length === 0 ? (
          <div className="mx-3 my-2 p-4 rounded-md border border-[var(--border)] text-[12.5px] text-[var(--text-muted)] space-y-2">
            <div className="font-medium text-[var(--text-primary)]">No conflict markers left in this file.</div>
            <div>Check the result, then mark it resolved to stage it.</div>
            <div className="flex gap-1.5">
              <Btn tone="primary" onClick={() => void markResolved(true)} disabled={busy}>
                <Check size={12} /> Mark as resolved
              </Btn>
              <Btn tone="current" onClick={() => void wholeFile('current')} disabled={busy}>
                Use whole Current file
              </Btn>
              <Btn tone="incoming" onClick={() => void wholeFile('incoming')} disabled={busy}>
                Use whole Incoming file
              </Btn>
            </div>
          </div>
        ) : (
          segments.map((s, i) =>
            s.kind === 'text' ? (
              <div key={`t${i}`} className="px-3">
                <TextSegment
                  text={s.text}
                  line={s.line}
                  position={segments.length === 1 ? 'only' : i === 0 ? 'first' : i === segments.length - 1 ? 'last' : 'middle'}
                />
              </div>
            ) : (
              <ConflictBlockView
                key={`c${s.block.index}`}
                ref={(el) => {
                  blockRefs.current[s.block.index] = el;
                }}
                block={s.block}
                total={blocks.length}
                ctx={ctx}
                resolution={resolutions[s.block.index]}
                active={active === s.block.index}
                showBase={showBase}
                eol={eol}
                onFocus={() => setActive(s.block.index)}
                onResolve={(r) => resolveBlock(s.block.index, r)}
              />
            )
          )
        )}
      </div>
    </div>
  );
};

const WholeFileChoice: React.FC<{
  detail: ConflictDetail;
  busy: boolean;
  onPick: (a: 'current' | 'incoming' | 'delete') => void;
  onMark: () => void;
  onDone: () => void;
}> = ({ detail, busy, onPick, onMark, onDone }) => {
  const { kind, context: ctx } = detail;
  if (kind === 'none') {
    return (
      <div className="mx-3 my-2 p-4 rounded-md border border-[var(--border)] text-[12.5px] text-[var(--text-muted)] space-y-2">
        <div className="font-medium text-[var(--text-primary)]">This file is no longer conflicted.</div>
        <Btn onClick={onDone}>Close</Btn>
      </div>
    );
  }
  const hasCurrent = detail.current !== null || kind === 'both_modified' || kind === 'both_added' || kind === 'deleted_by_them' || kind === 'added_by_us';
  const hasIncoming = detail.incoming !== null || kind === 'both_modified' || kind === 'both_added' || kind === 'deleted_by_us' || kind === 'added_by_them';
  return (
    <div className="mx-3 my-2 p-4 rounded-md border border-[var(--border)] text-[12.5px] text-[var(--text-muted)] space-y-3">
      <div>
        <div className="font-medium text-[var(--text-primary)]">{KIND_TEXT[kind]}</div>
        <div className="mt-0.5">
          {detail.binary
            ? 'This file is binary or too large to merge line by line. Pick the version to keep.'
            : 'There is nothing to merge line by line. Pick what should happen to the file.'}
        </div>
      </div>
      <div className="flex flex-wrap gap-1.5">
        {hasCurrent && (
          <Btn tone="current" disabled={busy} onClick={() => onPick('current')} title={sideTitle(ctx, 'current')}>
            Keep Current ({ctx.current.label || 'ours'})
          </Btn>
        )}
        {hasIncoming && (
          <Btn tone="incoming" disabled={busy} onClick={() => onPick('incoming')} title={sideTitle(ctx, 'incoming')}>
            Keep Incoming ({ctx.incoming.label || 'theirs'})
          </Btn>
        )}
        <Btn tone="danger" disabled={busy} onClick={() => onPick('delete')}>
          <Trash2 size={11} /> Delete file
        </Btn>
        {detail.working !== null && (
          <Btn disabled={busy} onClick={onMark} title="Stage the file as it is on disk now">
            <Check size={11} /> Keep file as on disk
          </Btn>
        )}
      </div>
    </div>
  );
};

export default MergeEditor;
