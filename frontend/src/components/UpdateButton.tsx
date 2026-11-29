import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { CircleArrowDown, ExternalLink, LoaderCircle, RefreshCw } from 'lucide-react';
import { api, type UpdateInfo } from '../api';

/** First background check shortly after launch, then every few hours. */
const FIRST_CHECK_MS = 8_000;
const RECHECK_MS = 6 * 60 * 60 * 1000;

type Phase = 'idle' | 'checking' | 'installing';

const errText = (e: unknown) => (e instanceof Error ? e.message : String(e)).trim() || 'unknown error';

async function openUrl(url: string) {
  try {
    await api.openExternalUrl(url);
  } catch {
    window.open(url, '_blank', 'noopener');
  }
}

/**
 * Activity-bar update control: a "check for updates" icon normally, an accent download icon
 * with a dot when a newer release is out. Clicking that opens a small popover to restart into
 * the update (Windows Setup installs) or open the release page (everything else).
 */
export const UpdateButton: React.FC<{ onToast: (msg: string, isError?: boolean) => void }> = ({ onToast }) => {
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [phase, setPhase] = useState<Phase>('idle');
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<{ left: number; bottom: number } | null>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const toastRef = useRef(onToast);
  toastRef.current = onToast;

  const check = useCallback(async (manual: boolean) => {
    setPhase((p) => (p === 'installing' ? p : 'checking'));
    try {
      const res = await api.updateCheck();
      setInfo(res);
      if (manual) {
        if (res.available) setOpen(true);
        else toastRef.current(`Vireo ${res.current} is up to date.`);
      }
    } catch (e) {
      // Background checks stay quiet (offline, rate-limited); only a click reports failure.
      if (manual) toastRef.current(`Couldn't check for updates: ${errText(e)}`, true);
    } finally {
      setPhase((p) => (p === 'checking' ? 'idle' : p));
    }
  }, []);

  useEffect(() => {
    const first = window.setTimeout(() => void check(false), FIRST_CHECK_MS);
    const every = window.setInterval(() => void check(false), RECHECK_MS);
    return () => {
      window.clearTimeout(first);
      window.clearInterval(every);
    };
  }, [check]);

  useLayoutEffect(() => {
    if (!open || !btnRef.current) return;
    const r = btnRef.current.getBoundingClientRect();
    setPos({ left: r.right + 10, bottom: Math.max(8, window.innerHeight - r.bottom) });
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      const t = e.target as Node;
      if (!popRef.current?.contains(t) && !btnRef.current?.contains(t)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpen(false);
    };
    window.addEventListener('mousedown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('mousedown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [open]);

  const install = async () => {
    if (!info) return;
    if (!info.can_install) {
      setOpen(false);
      await openUrl(info.release_url);
      return;
    }
    setPhase('installing');
    try {
      await api.updateInstall();
      // The backend quits the app now; Setup installs and starts Vireo again.
    } catch (e) {
      setPhase('idle');
      onToast(`Update failed: ${errText(e)}`, true);
    }
  };

  const available = !!info?.available;
  const busy = phase !== 'idle';
  const title =
    phase === 'installing'
      ? 'Downloading update…'
      : phase === 'checking'
        ? 'Checking for updates…'
        : available
          ? `Update available: Vireo ${info!.latest}`
          : info
            ? `Check for updates (Vireo ${info.current} is up to date)`
            : 'Check for updates';

  return (
    <>
      <button
        ref={btnRef}
        onClick={() => (available ? setOpen((o) => !o) : phase === 'idle' && void check(true))}
        className={`relative w-9 h-9 flex items-center justify-center rounded-lg cursor-pointer transition-colors ${
          available
            ? 'text-[var(--accent)] hover:bg-[var(--bg-hover)]'
            : 'text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)]'
        } ${open ? 'bg-[var(--bg-active)]' : ''}`}
        title={title}
        aria-label={title}
        aria-haspopup={available ? 'dialog' : undefined}
        aria-expanded={available ? open : undefined}
      >
        {busy ? (
          <LoaderCircle size={18} className="animate-spin" />
        ) : available ? (
          <CircleArrowDown size={19} />
        ) : (
          <RefreshCw size={17} />
        )}
        {available && !busy && (
          <span className="absolute top-1.5 right-1.5 w-2 h-2 rounded-full bg-[var(--accent)] ring-2 ring-[var(--bg-activity)]" />
        )}
      </button>

      {open && info && pos && (
        <div
          ref={popRef}
          role="dialog"
          aria-label="Update available"
          style={{ left: pos.left, bottom: pos.bottom }}
          className="fixed z-[1000] w-64 rounded-xl border border-[var(--border)] bg-[var(--bg-elevated)] text-[var(--text-primary)] shadow-[0_12px_32px_-8px_rgba(0,0,0,0.6),0_2px_6px_rgba(0,0,0,0.35)] p-3 text-[12px] select-none"
        >
          <div className="flex items-center gap-2.5">
            <span className="w-7 h-7 shrink-0 rounded-lg flex items-center justify-center bg-[color-mix(in_srgb,var(--accent)_18%,transparent)] text-[var(--accent)]">
              <CircleArrowDown size={15} />
            </span>
            <div className="min-w-0 flex-1 leading-tight">
              <div className="text-[13px] font-medium truncate">Update available</div>
              <div className="mt-0.5 text-[var(--text-muted)] tabular-nums truncate">
                {info.current} <span aria-hidden>→</span> {info.latest}
              </div>
            </div>
            <button
              onClick={() => void openUrl(info.release_url)}
              className="w-6 h-6 shrink-0 flex items-center justify-center rounded-md text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)] cursor-pointer transition-colors"
              title="Release notes"
              aria-label="Release notes"
            >
              <ExternalLink size={13} />
            </button>
          </div>

          {phase === 'installing' ? (
            <div className="mt-3 h-7 flex items-center gap-2 text-[var(--text-muted)] whitespace-nowrap">
              <LoaderCircle size={13} className="animate-spin shrink-0" />
              Downloading update…
            </div>
          ) : (
            <div className="mt-3 flex items-center justify-end gap-1.5">
              <button
                onClick={() => setOpen(false)}
                className="h-7 px-2.5 rounded-md text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)] cursor-pointer transition-colors whitespace-nowrap"
              >
                Later
              </button>
              <button
                onClick={() => void install()}
                className="h-7 px-3 rounded-md bg-[var(--accent)] text-[var(--accent-fg)] font-medium cursor-pointer hover:opacity-90 transition-opacity whitespace-nowrap"
                title={info.can_install ? 'Vireo closes and reopens. Save open edits first.' : 'Open the release page'}
              >
                {info.can_install ? 'Restart to update' : 'Download'}
              </button>
            </div>
          )}
        </div>
      )}
    </>
  );
};
