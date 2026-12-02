import { useEffect, useRef, useSyncExternalStore } from 'react';
import type { RefObject } from 'react';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import { WebLinksAddon } from '@xterm/addon-web-links';
import { Unicode11Addon } from '@xterm/addon-unicode11';
import { WebglAddon } from '@xterm/addon-webgl';
import '@xterm/xterm/css/xterm.css';
import { wsUrl } from '../api';
import { isUsableDrag, readDrop, shellQuote, uploadDropped } from '../utils/dnd';
import type { LiteTheme } from '../themes';
import { setPref } from '../prefs';

const PRIMARY_FONT = 'JetBrains Mono Variable';
// Nerd Font fallbacks render prompt icons (powerlevel10k, starship, oh-my-posh) that JetBrains
// Mono lacks; text keeps the primary font because the browser falls back per glyph.
const NERD_FALLBACKS =
  "'Symbols Nerd Font Mono', 'JetBrainsMono Nerd Font Mono', 'MesloLGS NF', 'MesloLGLDZ Nerd Font Mono', 'MesloLGM Nerd Font Mono', 'Hack Nerd Font Mono', 'CaskaydiaCove Nerd Font Mono', 'FiraCode Nerd Font Mono'";
const FONT_FAMILY = `'${PRIMARY_FONT}', 'JetBrains Mono', 'Cascadia Code', ${NERD_FALLBACKS}, Menlo, Consolas, monospace`;
const IS_WINDOWS = typeof navigator !== 'undefined' && /Windows/i.test(navigator.userAgent);

/**
 * Debounce for the PTY resize only (ConPTY redraws the whole screen on every resize). Local
 * terminal grid reflow is also throttled during drags to avoid reflowing 3000 lines at 60 Hz.
 */
const PTY_RESIZE_DEBOUNCE_MS = 120;
const LOCAL_RESIZE_THROTTLE_MS = 48;
/** Never push a smaller grid than this to the PTY; a collapsed/hidden host measures ~2x1. */
const MIN_COLS = 10;
const MIN_ROWS = 3;
/** Output bytes the terminal must finish writing before we ACK them (server pauses at 128 KiB). */
const ACK_STEP = 32 * 1024;
/** Flush coalesced binary frames immediately once buffered bytes reach this cap. */
const WRITE_BATCH_MAX_BYTES = 64 * 1024;
const MAX_RECONNECTS = 6;
/** Instant wheel scrolling (matches VS Code default; avoids fighting WebGL/rAF updates). */
const SMOOTH_SCROLL_MS = 0;
/** WebGL context losses tolerated in a burst before falling back to the DOM renderer. */
const MAX_WEBGL_RESTORES = 4;
/** Keep up to 4 warm WebGL2 terminal contexts across tab switches (xterm shares the CharAtlas). */
const MAX_WEBGL_POOL = 4;
/** Delay before releasing WebGL contexts after the whole terminal dock is collapsed. */
const WEBGL_HIDE_GRACE_MS = 5000;

interface WebglPoolEntry {
  id: number;
  evict: () => void;
}
let nextWebglPoolId = 1;
const webglPool: WebglPoolEntry[] = [];

function touchWebglPool(entry: WebglPoolEntry): void {
  const idx = webglPool.findIndex((e) => e.id === entry.id);
  if (idx !== -1) webglPool.splice(idx, 1);
  webglPool.push(entry);
  while (webglPool.length > MAX_WEBGL_POOL) {
    const oldest = webglPool.shift();
    if (oldest && oldest.id !== entry.id) oldest.evict();
  }
}

function removeFromWebglPool(id: number): void {
  const idx = webglPool.findIndex((e) => e.id === id);
  if (idx !== -1) webglPool.splice(idx, 1);
}

/**
 * Matches terminal-generated replies to VT queries (DA1/DA2, CPR/DSR, DECRPM, OSC 10/11/12 color
 * reports). Dropped while replaying history so stale queries do not answer into the live shell,
 * while real user keystrokes typed during replay are queued instead of discarded.
 */
const TERMINAL_QUERY_REPLY_RE =
  /^(?:\x1b\[\?[\d;]*c|\x1b\[>[\d;]*c|\x1b\[\d+;\d+R|\x1b\[\??[\d;]*\$\d+y|\x1b\]1[012];[^\x07\x1b]*(?:\x07|\x1b\\))+$/;

function isTerminalQueryReply(data: string): boolean {
  return data.startsWith('\x1b') && TERMINAL_QUERY_REPLY_RE.test(data);
}

// ---------------------------------------------------------------------------
// Engine selection (persisted). xterm.js + WebGL is the default; ghostty-web
// (libghostty-vt compiled to WASM) is available as an opt-in engine.
// ---------------------------------------------------------------------------

export type TerminalEngine = 'xterm' | 'ghostty';
const ENGINE_KEY = 'vireo.terminalEngine';
const engineListeners = new Set<() => void>();

function readEngine(): TerminalEngine {
  try {
    return localStorage.getItem(ENGINE_KEY) === 'ghostty' ? 'ghostty' : 'xterm';
  } catch {
    return 'xterm';
  }
}

export function setTerminalEngine(engine: TerminalEngine): void {
  setPref(ENGINE_KEY, engine);
  engineListeners.forEach((l) => l());
}

export function useTerminalEngine(): [TerminalEngine, (e: TerminalEngine) => void] {
  const engine = useSyncExternalStore(
    (cb) => {
      engineListeners.add(cb);
      window.addEventListener('storage', cb);
      return () => {
        engineListeners.delete(cb);
        window.removeEventListener('storage', cb);
      };
    },
    readEngine,
    () => 'xterm' as TerminalEngine
  );
  return [engine, setTerminalEngine];
}

/** End a persistent PTY session on the backend (tab closed, agent relaunched, ...). */
export function killPtySession(sid: string): void {
  fetch(`/api/pty/kill?sid=${encodeURIComponent(sid)}`, { method: 'POST', keepalive: true }).catch(
    () => {}
  );
}

/**
 * Holds a backend PTY session for a tab whose emulator was freed (parked): the backend keeps the
 * shell alive as attached but streams nothing. `onExit` fires if the shell ends meanwhile (or is
 * already gone). Showing the tab again re-attaches normally and the screen is replayed.
 */
export function useParkedPty(sessionKey: string, onExit: () => void) {
  const exitRef = useRef(onExit);
  exitRef.current = onExit;
  useEffect(() => {
    let disposed = false;
    let attempt = 0;
    let timer = 0;
    let sock: WebSocket | null = null;
    const connect = () => {
      const s = new WebSocket(wsUrl(`/ws/pty?${new URLSearchParams({ sid: sessionKey, parked: 'true' })}`));
      sock = s;
      s.onopen = () => {
        attempt = 0;
      };
      s.onclose = (ev) => {
        if (disposed || sock !== s) return;
        if (ev.code === 1000) return exitRef.current();
        if (attempt >= MAX_RECONNECTS) return;
        attempt += 1;
        timer = window.setTimeout(connect, Math.min(4000, 300 * 2 ** attempt));
      };
    };
    connect();
    return () => {
      disposed = true;
      window.clearTimeout(timer);
      sock?.close();
    };
  }, [sessionKey]);
}

export interface PtyTerminalOptions {
  /**
   * Stable id of the backend shell. The same id re-attaches to the running shell (page reload,
   * dropped socket, panel remount, engine switch); a new id starts a fresh shell and kills the
   * previous one.
   */
  sessionKey: string;
  cmd?: string;
  /** End the session when `cmd` finishes (Run tasks) instead of leaving a shell behind. */
  once?: boolean;
  /** Working directory relative to the workspace root. */
  cwd?: string;
  /** Extra environment variables for the spawned shell. */
  env?: Record<string, string>;
  active: boolean;
  /** False while the whole terminal dock is collapsed (tabs stay mounted but must go idle). */
  visible?: boolean;
  theme: LiteTheme;
  fontSize: number;
  scrollback: number;
  exitMessage: string;
  focusOnOpen?: boolean;
  /**
   * The shell's process ended (the backend closed the session normally). `code` is its exit
   * code when the backend reports one (`once` sessions).
   */
  onExit?: (code: number | null) => void;
}

/** Clean plain-text tail of the terminal, read from the parsed buffer (no ANSI). */
export function readTerminalTail(term: Terminal, maxLines = 150): string {
  const buf = term.buffer.active;
  const end = buf.length;
  const lines: string[] = [];
  for (let i = Math.max(0, end - maxLines); i < end; i++) {
    const line = buf.getLine(i);
    if (!line) continue;
    const text = line.translateToString(true);
    if (line.isWrapped && lines.length > 0) lines[lines.length - 1] += text;
    else lines.push(text);
  }
  return lines.join('\n').replace(/\n{3,}/g, '\n\n').trimEnd();
}

async function waitForFont(fontSize: number, timeoutMs = 200): Promise<boolean> {
  if (typeof document === 'undefined' || !document.fonts) return true;
  const loaded = Promise.all([
    document.fonts.load(`400 ${fontSize}px '${PRIMARY_FONT}'`),
    document.fonts.load(`700 ${fontSize}px '${PRIMARY_FONT}'`),
  ]).then(() => true);
  const timeout = new Promise<boolean>((resolve) => window.setTimeout(() => resolve(false), timeoutMs));
  try {
    return await Promise.race([loaded, timeout]);
  } catch {
    return false;
  }
}

interface FitLike {
  proposeDimensions(): { cols: number; rows: number } | undefined;
}

interface Built {
  term: Terminal;
  fit: FitLike;
  engine: TerminalEngine;
}

function buildXterm(opts: PtyTerminalOptions, host: HTMLElement): Built {
  const term = new Terminal({
    cursorBlink: false,
    fontSize: opts.fontSize,
    lineHeight: 1.38,
    fontFamily: FONT_FAMILY,
    theme: opts.theme.terminal,
    scrollback: opts.scrollback,
    smoothScrollDuration: SMOOTH_SCROLL_MS,
    overviewRuler: { width: 8 },
    allowProposedApi: true,
    ...(IS_WINDOWS ? { windowsPty: { backend: 'conpty' as const, buildNumber: 22621 } } : {}),
  });
  const fit = new FitAddon();
  term.loadAddon(fit);
  term.loadAddon(new WebLinksAddon());
  term.loadAddon(new Unicode11Addon());
  term.unicode.activeVersion = '11';
  term.open(host);
  return { term, fit, engine: 'xterm' };
}

async function buildGhostty(opts: PtyTerminalOptions, host: HTMLElement): Promise<Built> {
  const g = await import('ghostty-web');
  await g.init();
  const term = new g.Terminal({
    cursorBlink: false,
    fontSize: opts.fontSize,
    fontFamily: FONT_FAMILY,
    theme: opts.theme.terminal,
    scrollback: opts.scrollback,
  });
  const fit = new g.FitAddon();
  term.loadAddon(fit);
  term.open(host);
  // ghostty-web makes the host contenteditable (for IME/paste), so the browser draws its own
  // text caret there on top of the canvas cursor: the "second cursor".
  host.style.caretColor = 'transparent';
  host.style.outline = 'none';
  return { term: term as unknown as Terminal, fit, engine: 'ghostty' };
}

/**
 * Shared terminal <-> /ws/pty wiring for the bottom terminal and the CLI agent pane.
 *
 * Client: pooled eager WebGL2 rendering + Unicode 11 (xterm engine), preloaded font metrics before
 * ConPTY spawn, rAF-coalesced binary writes, ACK flow control, throttled splitter reflow with
 * debounced PTY resize, and reconnect with screen replay (dropping VT query replies while queueing
 * user keystrokes).
 */
export function usePtyTerminal(
  hostRef: RefObject<HTMLDivElement | null>,
  options: PtyTerminalOptions
) {
  const [engine] = useTerminalEngine();
  const termRef = useRef<Terminal | null>(null);
  const controlRef = useRef<{ refit: (immediate?: boolean) => void; sync: () => void } | null>(null);
  const optsRef = useRef(options);
  optsRef.current = options;
  const prevKeyRef = useRef<string | null>(null);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    host.dataset.ptyTerminal = 'true';
    let disposed = false;
    let teardown: (() => void) | null = null;
    const opts = optsRef.current;
    const { fontSize, cmd, exitMessage, sessionKey } = opts;

    // The session this hook used to own is no longer wanted (new workspace / relaunch).
    if (prevKeyRef.current && prevKeyRef.current !== sessionKey) killPtySession(prevKeyRef.current);
    prevKeyRef.current = sessionKey;

    const start = async () => {
      // Preload JetBrains Mono Variable (regular + bold) before opening xterm so CharSizeService
      // measures exact metrics on byte 0 and ConPTY starts at the real cols x rows without a
      // mid-startup resize redraw. Local embedded .woff2 typically resolves in <15 ms.
      const fontReadyBeforeOpen = await waitForFont(fontSize, 200);
      if (disposed) return;

      let built: Built;
      try {
        built = engine === 'ghostty' ? await buildGhostty(opts, host) : buildXterm(opts, host);
      } catch (err) {
        console.warn('Falling back to xterm.js:', err);
        host.replaceChildren();
        built = buildXterm(opts, host);
      }
      const { term, fit } = built;
      if (disposed) {
        term.dispose();
        return;
      }
      termRef.current = term;
      // ghostty-web parses synchronously (its write callback is a rAF that stops in the
      // background), so for it "written" means "handed to write()".
      const syncWrites = built.engine === 'ghostty';

      const wantLive = () => !document.hidden && optsRef.current.active && optsRef.current.visible !== false;
      const wantDockVisible = () => optsRef.current.visible !== false;
      const poolId = nextWebglPoolId++;
      let webglAddon: WebglAddon | null = null;
      let webglBroken = built.engine !== 'xterm';
      let webglLosses = 0;
      let webglRestoreTimer = 0;
      let webglStableTimer = 0;
      let webglHideTimer = 0;

      const releaseWebgl = () => {
        window.clearTimeout(webglStableTimer);
        webglStableTimer = 0;
        removeFromWebglPool(poolId);
        if (!webglAddon) return;
        const addon = webglAddon;
        webglAddon = null;
        try {
          addon.dispose();
        } catch {
          // already disposed by context loss
        }
      };

      const attachWebgl = () => {
        if (webglBroken || disposed || !wantDockVisible()) return;
        if (webglAddon) {
          if (optsRef.current.active) touchWebglPool({ id: poolId, evict: releaseWebgl });
          return;
        }
        if (host.clientWidth < 40 || host.clientHeight < 30) return;
        try {
          const addon = new WebglAddon();
          addon.onContextLoss(() => {
            if (webglAddon === addon) releaseWebgl();
            else {
              try {
                addon.dispose();
              } catch {
                // ignore
              }
            }
            webglLosses += 1;
            if (webglLosses > MAX_WEBGL_RESTORES) {
              webglBroken = true;
              return;
            }
            window.clearTimeout(webglRestoreTimer);
            webglRestoreTimer = window.setTimeout(() => {
              webglRestoreTimer = 0;
              if (!disposed) sync();
            }, 400 * webglLosses);
          });
          term.loadAddon(addon);
          webglAddon = addon;
          touchWebglPool({ id: poolId, evict: releaseWebgl });
          // If the context stays healthy for 10 s, forgive earlier transient losses (sleep/wake).
          window.clearTimeout(webglStableTimer);
          webglStableTimer = window.setTimeout(() => {
            webglStableTimer = 0;
            webglLosses = 0;
          }, 10_000);
        } catch {
          webglBroken = true; // WebGL2 unavailable: keep the DOM renderer
        }
      };

      /** Apply visibility-dependent settings: cursor blink timer + pooled WebGL2 lifecycle. */
      const sync = () => {
        try {
          const blink = wantLive();
          if (term.options.cursorBlink !== blink) term.options.cursorBlink = blink;
        } catch {
          // some engines cannot change options live
        }
        if (wantDockVisible()) {
          window.clearTimeout(webglHideTimer);
          webglHideTimer = 0;
          if (optsRef.current.active) attachWebgl();
        } else if (webglAddon && !webglHideTimer) {
          // Release GPU memory when the whole terminal dock stays collapsed, but keep WebGL
          // warm across quick toggle/tab switches so there is zero DomRenderer fallback thrash.
          webglHideTimer = window.setTimeout(() => {
            webglHideTimer = 0;
            if (!disposed && !wantDockVisible()) releaseWebgl();
          }, WEBGL_HIDE_GRACE_MS);
        }
      };
      const onVisibility = () => sync();
      document.addEventListener('visibilitychange', onVisibility);

      let sock: WebSocket | null = null;
      let lastSent = '';
      const sendResize = () => {
        if (!sock || sock.readyState !== WebSocket.OPEN) return;
        const key = `${term.cols}x${term.rows}`;
        if (key === lastSent) return;
        lastSent = key;
        sock.send(JSON.stringify({ type: 'resize', cols: term.cols, rows: term.rows }));
      };

      /** Fit to the host. Returns false (and changes nothing) while hidden or collapsed. */
      const fitNow = (): boolean => {
        if (disposed || host.clientWidth < 40 || host.clientHeight < 30) return false;
        try {
          const dims = fit.proposeDimensions();
          if (!dims || !Number.isFinite(dims.cols) || !Number.isFinite(dims.rows)) return false;
          if (dims.cols < MIN_COLS || dims.rows < MIN_ROWS) return false;
          if (dims.cols !== term.cols || dims.rows !== term.rows) term.resize(dims.cols, dims.rows);
          return true;
        } catch {
          return false;
        }
      };

      let resizeTimer = 0;
      let localResizeTimer = 0;
      let fitFrame = 0;
      let lastLocalFitAt = 0;
      const schedulePtyResize = () => {
        window.clearTimeout(resizeTimer);
        resizeTimer = window.setTimeout(sendResize, PTY_RESIZE_DEBOUNCE_MS);
      };
      const runFit = () => {
        lastLocalFitAt = performance.now();
        if (fitNow()) {
          sync();
          schedulePtyResize();
        }
      };
      // Coalesce rapid ResizeObserver events (e.g. splitter drags) to avoid reflowing 3000-line
      // scrollback 60 times/sec while still keeping the grid snappy and settling immediately.
      const refit = (immediate = false) => {
        if (immediate) {
          cancelAnimationFrame(fitFrame);
          fitFrame = 0;
          window.clearTimeout(localResizeTimer);
          localResizeTimer = 0;
          runFit();
          return;
        }
        const elapsed = performance.now() - lastLocalFitAt;
        if (elapsed >= LOCAL_RESIZE_THROTTLE_MS) {
          if (fitFrame) return;
          fitFrame = requestAnimationFrame(() => {
            fitFrame = 0;
            runFit();
          });
        } else if (!localResizeTimer) {
          localResizeTimer = window.setTimeout(() => {
            localResizeTimer = 0;
            if (!disposed) runFit();
          }, LOCAL_RESIZE_THROTTLE_MS - elapsed);
        }
      };
      controlRef.current = { refit, sync };

      // Return value means "let the terminal process this key" for xterm.js, but "I handled
      // it, skip default handling" for ghostty-web, so the two are inverted.
      const HANDLED = built.engine === 'ghostty';
      const sendInput = (data: string) => {
        if (!disposed && sock && sock.readyState === WebSocket.OPEN) {
          sock.send(JSON.stringify({ type: 'input', data }));
        }
      };
      term.attachCustomKeyEventHandler((ev) => {
        // The terminal encodes Shift+Enter as a plain CR, so CLI agents (Claude Code, Codex)
        // submit instead of starting a new line. Send LF (Ctrl+J) instead: those CLIs treat it
        // as "insert newline", and plain shells treat it like Enter, as before. Every event
        // phase is swallowed so the keypress can't still emit a CR.
        if (ev.key === 'Enter' && ev.shiftKey && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
          ev.preventDefault();
          if (ev.type === 'keydown') sendInput('\n');
          return HANDLED;
        }
        if (ev.type !== 'keydown') return !HANDLED;
        if (!(ev.ctrlKey || ev.metaKey) || ev.altKey) return !HANDLED;
        const key = ev.key.toLowerCase();
        if (key === 'c' && term.hasSelection()) {
          const sel = term.getSelection();
          if (sel) {
            navigator.clipboard?.writeText(sel).catch(() => {});
            term.clearSelection();
          }
          return HANDLED;
        }
        if (key === 'v') {
          // Must report "not handled" for both engines: ghostty-web preventDefault()s any key
          // its handler claims, which would cancel the native `paste` event (handled below) that
          // carries the clipboard without the permission prompt navigator.clipboard.read* shows.
          return false;
        }
        return !HANDLED;
      });

      // term.paste honours bracketed-paste mode; xterm.js also normalises newlines to CR,
      // ghostty-web does not, so do it here for both (idempotent).
      const pasteText = (text: string) => {
        if (disposed || !text) return;
        term.paste(text.replace(/\r?\n/g, '\r'));
      };
      // Image on the clipboard (no text): the browser already holds the bytes, so save them
      // straight to disk through the local backend and paste the path. CLI agents treat a pasted
      // image path as an attachment. This skips the agent's own (slow) OS-clipboard read via a
      // spawned PowerShell; that key remains the fallback if the upload fails.
      const pasteImageKey = IS_WINDOWS ? '\x1bv' : '\x16'; // Alt+V on Windows, Ctrl+V elsewhere
      const onPaste = (ev: ClipboardEvent) => {
        ev.preventDefault();
        ev.stopPropagation();
        if (disposed) return;
        const dt = ev.clipboardData;
        const text = dt?.getData('text/plain');
        if (text) return pasteText(text);
        const images = Array.from(dt?.files ?? []).filter((f) => f.type.startsWith('image/'));
        if (images.length === 0) return sendInput(pasteImageKey);
        Promise.allSettled(images.map(uploadDropped)).then((res) => {
          const saved = res.flatMap((r) => (r.status === 'fulfilled' ? [r.value] : []));
          if (saved.length > 0) pasteText(saved.map(shellQuote).join(' ') + ' ');
          else if (!disposed) sendInput(pasteImageKey);
        });
      };
      host.addEventListener('paste', onPaste, true);

      // Drag-and-drop: Vireo files paste their absolute path; OS files are saved to a temp
      // folder first (browsers hide real paths) and that path is pasted. Works for plain shells
      // and for CLI agents (they read pasted paths as file/image references).
      const onDragOver = (ev: DragEvent) => {
        if (!isUsableDrag(ev.dataTransfer)) return;
        ev.preventDefault();
        if (ev.dataTransfer) ev.dataTransfer.dropEffect = 'copy';
      };
      const onDrop = (ev: DragEvent) => {
        if (!isUsableDrag(ev.dataTransfer)) return;
        ev.preventDefault();
        ev.stopPropagation();
        const { paths, files } = readDrop(ev.dataTransfer);
        const out = paths.map((p) => p.abs);
        const paste = () => {
          if (disposed || out.length === 0) return;
          term.paste(out.map(shellQuote).join(' ') + ' ');
          term.focus();
        };
        if (files.length === 0) return paste();
        Promise.allSettled(files.map(uploadDropped)).then((res) => {
          for (const r of res) if (r.status === 'fulfilled') out.push(r.value);
          paste();
        });
      };
      host.addEventListener('dragover', onDragOver);
      host.addEventListener('drop', onDrop);

      // Replayed history can contain VT queries; drop automated terminal replies while replaying,
      // but queue real user keystrokes so typing right on tab open/reconnect is never lost.
      let replaying = true;
      let queuedInput: string[] = [];
      let flushPending: () => void = () => {};
      let cancelPending: () => void = () => {};
      const flushQueuedInput = () => {
        if (queuedInput.length === 0) return;
        const batch = queuedInput.join('');
        queuedInput = [];
        sendInput(batch);
      };
      const dataSub = term.onData((data) => {
        if (disposed) return;
        if (replaying) {
          if (!isTerminalQueryReply(data)) queuedInput.push(data);
          return;
        }
        if (sock && sock.readyState === WebSocket.OPEN) {
          flushPending(); // typing flushes pending output immediately so echo never lags
          sock.send(JSON.stringify({ type: 'input', data }));
        }
      });

      let attempt = 0;
      let reconnectTimer = 0;
      let ackTimer = 0;
      // The server replays the screen history on every (re)connect. Painting that replay shows a
      // blank screen and then a scroll-through (a visible flash), so keep the host invisible until
      // the replay has been parsed. The timer is a safety net in case "ready" never arrives.
      let revealTimer = 0;
      const reveal = () => {
        window.clearTimeout(revealTimer);
        revealTimer = 0;
        host.style.visibility = '';
      };
      const hideForReplay = () => {
        host.style.visibility = 'hidden';
        window.clearTimeout(revealTimer);
        revealTimer = window.setTimeout(reveal, 1200);
      };
      const connect = () => {
        const cols = Math.max(20, term.cols);
        const rows = Math.max(5, term.rows);
        const params = new URLSearchParams({
          cols: String(cols),
          rows: String(rows),
          sid: sessionKey,
        });
        if (cmd) params.set('cmd', cmd);
        if (cmd && optsRef.current.once) params.set('once', 'true');
        if (optsRef.current.cwd) params.set('cwd', optsRef.current.cwd);
        if (optsRef.current.env && Object.keys(optsRef.current.env).length > 0)
          params.set('env', JSON.stringify(optsRef.current.env));
        const s = new WebSocket(wsUrl(`/ws/pty?${params.toString()}`));
        s.binaryType = 'arraybuffer';
        sock = s;
        lastSent = ''; // always tell the (possibly pre-existing) shell our real size once
        replaying = true;
        queuedInput = [];
        hideForReplay();
        cancelPending();
        let written = 0;
        let acked = 0;
        const sendAck = () => {
          if (s.readyState === WebSocket.OPEN && written > acked) {
            acked = written;
            s.send(JSON.stringify({ type: 'ack', bytes: written }));
          }
        };
        const scheduleAck = () => {
          if (!ackTimer) {
            ackTimer = window.setTimeout(() => {
              ackTimer = 0;
              sendAck();
            }, 32);
          }
        };
        const writeBytes = (bytes: Uint8Array) => {
          if (syncWrites) {
            term.write(bytes);
            written += bytes.length;
            if (written - acked >= ACK_STEP) sendAck();
            else scheduleAck();
          } else {
            term.write(bytes, () => {
              written += bytes.length;
              if (written - acked >= ACK_STEP) sendAck();
              else scheduleAck();
            });
          }
        };

        // Frame-coalesced write queue: merges rapid binary WebSocket frames arriving within the
        // same render frame into a single `term.write()` call, keeping DEC 2026 sync frames intact
        // and cutting WriteBuffer / RenderDebouncer / GC overhead dramatically.
        let pendingChunks: Uint8Array[] = [];
        let pendingBytes = 0;
        let flushHandle = 0;
        let flushIsTimer = false;
        cancelPending = () => {
          if (flushHandle) {
            if (flushIsTimer) window.clearTimeout(flushHandle);
            else cancelAnimationFrame(flushHandle);
            flushHandle = 0;
          }
          pendingChunks = [];
          pendingBytes = 0;
        };
        flushPending = () => {
          if (flushHandle) {
            if (flushIsTimer) window.clearTimeout(flushHandle);
            else cancelAnimationFrame(flushHandle);
            flushHandle = 0;
          }
          if (pendingChunks.length === 0 || disposed || sock !== s) {
            pendingChunks = [];
            pendingBytes = 0;
            return;
          }
          let merged = pendingChunks[0];
          if (pendingChunks.length > 1) {
            merged = new Uint8Array(pendingBytes);
            let off = 0;
            for (const chunk of pendingChunks) {
              merged.set(chunk, off);
              off += chunk.length;
            }
          }
          pendingChunks = [];
          pendingBytes = 0;
          writeBytes(merged);
        };
        const enqueueBytes = (bytes: Uint8Array) => {
          pendingChunks.push(bytes);
          pendingBytes += bytes.length;
          if (pendingBytes >= WRITE_BATCH_MAX_BYTES) {
            flushPending();
            return;
          }
          if (!flushHandle) {
            if (wantLive()) {
              flushIsTimer = false;
              flushHandle = requestAnimationFrame(flushPending);
            } else {
              // rAF pauses when hidden/backgrounded; use a timer so background tabs still drain & ACK.
              flushIsTimer = true;
              flushHandle = window.setTimeout(flushPending, 16);
            }
          }
        };

        s.onopen = () => {
          if (disposed) return;
          if (attempt > 0) term.reset(); // the server replays the whole screen history
          attempt = 0;
          sendResize();
          if (optsRef.current.focusOnOpen) term.focus();
        };
        s.onmessage = (ev) => {
          if (disposed) return;
          if (typeof ev.data === 'string') {
            flushPending(); // keep text frames ordered after any coalesced binary output
            if (ev.data.startsWith('{"type":"ready"')) {
              if (syncWrites) {
                replaying = false;
                flushQueuedInput();
                requestAnimationFrame(reveal);
              } else {
                // writes are ordered: this callback runs after all replayed bytes were parsed
                term.write('', () => {
                  replaying = false;
                  flushQueuedInput();
                  requestAnimationFrame(reveal);
                });
              }
            } else {
              term.write(ev.data);
            }
            return;
          }
          enqueueBytes(new Uint8Array(ev.data as ArrayBuffer));
        };
        s.onclose = (ev) => {
          if (disposed || sock !== s) return;
          flushPending();
          reveal();
          if (ev.code === 1000) {
            const m = /^exited:(\d+)$/.exec(ev.reason || '');
            const code = m ? Number(m[1]) : null;
            term.write(
              code !== null && code !== 0
                ? `\r\n\x1b[31m[Process exited with code ${code}]\x1b[0m\r\n`
                : '\r\n\x1b[90m' + exitMessage + '\x1b[0m\r\n'
            );
            optsRef.current.onExit?.(code);
            return;
          }
          if (attempt >= MAX_RECONNECTS) {
            term.write('\r\n\x1b[31m[Disconnected from backend]\x1b[0m\r\n');
            return;
          }
          attempt += 1;
          reconnectTimer = window.setTimeout(connect, Math.min(4000, 300 * 2 ** attempt));
        };
      };

      const ro = new ResizeObserver(() => refit(false));
      ro.observe(host);

      teardown = () => {
        window.clearTimeout(resizeTimer);
        window.clearTimeout(localResizeTimer);
        window.clearTimeout(webglRestoreTimer);
        window.clearTimeout(webglStableTimer);
        window.clearTimeout(webglHideTimer);
        cancelPending();
        cancelAnimationFrame(fitFrame);
        window.clearTimeout(revealTimer);
        host.style.visibility = '';
        window.clearTimeout(reconnectTimer);
        window.clearTimeout(ackTimer);
        document.removeEventListener('visibilitychange', onVisibility);
        ro.disconnect();
        dataSub.dispose();
        host.removeEventListener('paste', onPaste, true);
        host.removeEventListener('dragover', onDragOver);
        host.removeEventListener('drop', onDrop);
        releaseWebgl();
        if (sock) sock.close();
        controlRef.current = null;
        termRef.current = null;
        term.dispose();
      };

      fitNow();
      sync();
      connect();
      // Only if the initial 200 ms font preload timed out (cold cache), clear the WebGL atlas
      // and refit once the variable font finishes decoding.
      if (!fontReadyBeforeOpen && built.engine === 'xterm') {
        void document.fonts?.ready.then(() => {
          if (disposed) return;
          try {
            term.clearTextureAtlas();
          } catch {
            // best-effort
          }
          refit(true);
        });
      }
    };

    void start();

    return () => {
      disposed = true;
      teardown?.();
      delete host.dataset.ptyTerminal;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [options.sessionKey, engine]);

  useEffect(() => {
    if (!termRef.current) return;
    try {
      termRef.current.options.theme = options.theme.terminal;
    } catch {
      // some engines cannot retheme a live terminal
    }
  }, [options.theme]);

  const live = options.active && options.visible !== false;
  const prevLiveRef = useRef(false);
  useEffect(() => {
    controlRef.current?.sync();
    const becameLive = live && !prevLiveRef.current;
    prevLiveRef.current = live;
    if (!becameLive) return;
    controlRef.current?.refit(true);
    const t = window.setTimeout(() => termRef.current?.focus(), 20);
    return () => window.clearTimeout(t);
  }, [live, options.visible]);

  return { termRef };
}
