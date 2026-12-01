import { useEffect, useState } from 'react';
import { Binary } from '@phosphor-icons/react';
import { EmptyState, EmptyStateButton } from './ui/EmptyState';
import type { BlobRef, GitDiffRes } from '../types';
import { blobUrl, formatBytes, mediaKind } from '../utils/media';

type Mode = 'side' | 'overlay';

const CHECKER =
  'repeating-conic-gradient(color-mix(in srgb, var(--text-muted) 14%, transparent) 0% 25%, transparent 0% 50%) 0 0 / 16px 16px';

interface PaneProps {
  label: 'Before' | 'After';
  blob: BlobRef | null | undefined;
  kind: ReturnType<typeof mediaKind>;
  onDims?: (w: number, h: number) => void;
}

/** One side of the diff: the media itself when the webview can decode it, else just its facts. */
function Preview({ blob, kind, onDims }: Omit<PaneProps, 'label'>) {
  const [failed, setFailed] = useState(false);
  const url = blob ? blobUrl(blob) : '';
  useEffect(() => setFailed(false), [url]);
  if (!blob) return <span className="text-[11px] text-[var(--text-muted)]">Doesn't exist here</span>;
  if (failed) return <span className="text-[11px] text-[var(--text-muted)]">Can't decode this file</span>;
  if (kind === 'image')
    return (
      <img
        src={url}
        alt=""
        draggable={false}
        onLoad={(e) => onDims?.(e.currentTarget.naturalWidth, e.currentTarget.naturalHeight)}
        onError={() => setFailed(true)}
        className="max-w-full max-h-full object-contain"
        style={{ imageRendering: 'auto' }}
      />
    );
  if (kind === 'video')
    return <video src={url} controls onError={() => setFailed(true)} className="max-w-full max-h-full" />;
  if (kind === 'audio') return <audio src={url} controls onError={() => setFailed(true)} />;
  return <Binary size={28} className="text-[var(--text-muted)]" />;
}

function Pane({ label, blob, kind }: PaneProps) {
  const [dims, setDims] = useState<string | null>(null);
  const url = blob ? blobUrl(blob) : '';
  useEffect(() => setDims(null), [url]);
  const tone = label === 'Before' ? 'var(--removed-fg)' : 'var(--added-fg)';
  return (
    <div className="flex-1 min-w-0 min-h-0 flex flex-col">
      <div className="flex items-center gap-2 px-3 py-1.5 text-[11px] border-b border-[var(--border)] text-[var(--text-muted)]">
        <span className="font-medium" style={{ color: tone }}>
          {label}
        </span>
        {blob ? (
          <span className="font-mono truncate">
            {[dims, blob.size != null ? formatBytes(blob.size) : null].filter(Boolean).join(' · ')}
          </span>
        ) : (
          <span>{label === 'Before' ? 'Added' : 'Deleted'}</span>
        )}
      </div>
      <div className="flex-1 min-h-0 flex items-center justify-center p-4 overflow-auto" style={{ background: CHECKER }}>
        <Preview blob={blob} kind={kind} onDims={(w, h) => setDims(`${w}×${h}`)} />
      </div>
    </div>
  );
}

function Overlay({ before, after }: { before: BlobRef; after: BlobRef }) {
  const [mix, setMix] = useState(50);
  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <div className="flex items-center gap-3 px-3 py-1.5 text-[11px] text-[var(--text-muted)] border-b border-[var(--border)]">
        <span style={{ color: 'var(--removed-fg)' }}>Before</span>
        <input
          type="range"
          min={0}
          max={100}
          value={mix}
          onChange={(e) => setMix(Number(e.target.value))}
          className="w-48"
          aria-label="Blend before and after"
        />
        <span style={{ color: 'var(--added-fg)' }}>After</span>
      </div>
      <div className="flex-1 min-h-0 flex items-center justify-center p-4 overflow-auto" style={{ background: CHECKER }}>
        <div className="relative max-w-full max-h-full grid">
          <img
            src={blobUrl(before)}
            alt=""
            draggable={false}
            className="max-w-full max-h-full object-contain [grid-area:1/1]"
            style={{ opacity: 1 - mix / 100 }}
          />
          <img
            src={blobUrl(after)}
            alt=""
            draggable={false}
            className="max-w-full max-h-full object-contain [grid-area:1/1]"
            style={{ opacity: mix / 100 }}
          />
        </div>
      </div>
    </div>
  );
}

/**
 * Diff body for files with no text form (binary or oversized). Images, video and audio are shown
 * before / after straight from git; any other binary type shows its size change.
 */
export function MediaDiff({ diff, onOpenFile }: { diff: GitDiffRes; onOpenFile: () => void }) {
  const [mode, setMode] = useState<Mode>('side');
  const original = diff.blobs?.original ?? null;
  const modified = diff.blobs?.modified ?? null;
  const kind = mediaKind(diff.path);
  const previewable = kind === 'image' || kind === 'video' || kind === 'audio';

  if (!previewable || (!original && !modified)) {
    const sizes = [
      original?.size != null ? `Before ${formatBytes(original.size)}` : original ? null : 'New file',
      modified?.size != null ? `After ${formatBytes(modified.size)}` : modified ? null : 'Deleted',
    ].filter(Boolean);
    return (
      <EmptyState
        size="lg"
        icon={Binary}
        title={diff.too_large ? 'File too large to diff' : 'Binary file changed'}
        description={
          <span>
            <span className="font-mono text-[11.5px]">{diff.path}</span>
            {sizes.length > 0 && <span className="block mt-1">{sizes.join(' → ')}</span>}
          </span>
        }
        action={<EmptyStateButton onClick={onOpenFile}>Open file</EmptyStateButton>}
        className="flex-1"
      />
    );
  }

  const canBlend = kind === 'image' && !!original && !!modified;
  return (
    <div className="flex-1 min-h-0 flex flex-col">
      {canBlend && (
        <div className="flex items-center gap-1 px-3 py-1 border-b border-[var(--border)] text-[11px]">
          {(['side', 'overlay'] as const).map((m) => (
            <button
              key={m}
              onClick={() => setMode(m)}
              className={`px-2 py-0.5 rounded cursor-pointer ${
                mode === m
                  ? 'bg-[var(--bg-hover)] text-[var(--text-primary)]'
                  : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
              }`}
            >
              {m === 'side' ? 'Side by side' : 'Blend'}
            </button>
          ))}
        </div>
      )}
      {canBlend && mode === 'overlay' ? (
        <Overlay before={original!} after={modified!} />
      ) : (
        <div className="flex-1 min-h-0 flex divide-x divide-[var(--border)]">
          <Pane label="Before" blob={original} kind={kind} />
          <Pane label="After" blob={modified} kind={kind} />
        </div>
      )}
    </div>
  );
}
