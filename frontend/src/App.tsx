import { AgentUsage } from './components/AgentUsage';
import React, {
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import {
  AppWindow,
  Check,
  Crosshair,
  FolderGit2,
  FolderOpen,
  GitBranch,
  GitCommitHorizontal,
  GitCompare,
  GitFork,
  Keyboard,
  Rocket,
  Minus,
  Palette,
  PanelBottom,
  PanelLeft,
  PanelRight,
  Play,
  RotateCcw,
  Plus,
  Search,
  Settings,
  Upload,
  X,
  FileCode,
  GitMerge,
} from 'lucide-react';
import { diffLines } from 'diff';
import { AgentSettingsProvider } from './agentSettings';
import {
  canRunInTerminal,
  findAction,
  isTerminalEvent,
  shortcutLabel,
  tabSlotFromEvent,
  withShortcut,
  useKeybindings,
  type ActionId,
} from './keybindings';
import { api, wsUrl } from './api';
import type { AskpassPrompt } from './api';
import { AskpassDialog } from './components/AskpassDialog';
import { gitWriteActive } from './utils/gitWrites';
import {
  applyTheme,
  BUILTIN_THEMES,
  LiteTheme,
  parseVsCodeThemeJson,
} from './themes';
import type {
  CommitFileChange,
  GitDiffRes,
  GitStatusRes,
  OpenTab,
  TaskItem,
  ToastAction,
  WorkspaceInfo,
} from './types';
import { RunMenu, type TaskDraft } from './components/RunMenu';
import type { PendingTaskCommand, TaskLaunch } from './components/TerminalPanel';
import {
  activeFileTask,
  expandVars,
  rankTasks,
  slugify,
  useTaskPrefs,
} from './utils/tasks';
import { Sidebar, SidebarTab } from './components/Sidebar';
import { AgentEditsStrip } from './components/AgentEditsStrip';
import { FileIcon } from './components/FileIcon';
import { FloatingContextMenu, type ContextMenuItem } from './components/CommitContextMenu';
import { VireoLogo } from './components/VireoLogo';
import { WelcomeScreen } from './components/WelcomeScreen';
import Toast, { type ToastData } from './components/Toast';
import ResizeHandle from './components/ResizeHandle';
import {
  AGENT,
  SIDEBAR,
  TERMINAL,
  loadLayout,
  saveLayout,
  solveTerminalHeight,
  solveWidths,
  type PanelSide,
} from './layout';
import { flushPrefs, getBootstrap, hasPersistedPref, setPref, setPrefs } from './prefs';
import type { LiveTask } from './components/TerminalPanel';
import { EditorStatusItem } from './components/EditorStatusItem';
import { mediaKind } from './utils/media';

/** Files whose changes can add, remove or rename Run tasks. */
const TASK_SOURCE_RE =
  /(^|\/)(package\.json|Cargo\.toml|pyproject\.toml|go\.mod|[Mm]akefile|justfile|Taskfile\.ya?ml|(docker-)?compose\.ya?ml|deno\.jsonc?|tasks\.json|[^/]+\.(ps1|sh|bat|cmd))$/;

const loadDiffViewer = () => import('./components/DiffViewer');
const DiffViewer = lazy(() =>
  loadDiffViewer().then((m) => ({ default: m.DiffViewer }))
);
const SettingsPage = lazy(() =>
  import('./components/SettingsPage').then((m) => ({ default: m.SettingsPage }))
);
const ShortcutsPage = lazy(() =>
  import('./components/ShortcutsPage').then((m) => ({ default: m.ShortcutsPage }))
);
const ReleasePage = lazy(() =>
  import('./components/release/ReleasePage').then((m) => ({ default: m.ReleasePage }))
);
const MergeEditor = lazy(() =>
  import('./components/MergeEditor').then((m) => ({ default: m.MergeEditor }))
);
const CommitGraphView = lazy(() =>
  import('./components/CommitGraphView').then((m) => ({ default: m.CommitGraphView }))
);
const CodeEditor = lazy(() =>
  import('./components/CodeEditor').then((m) => ({ default: m.CodeEditor }))
);
const loadTerminalPanel = () => import('./components/TerminalPanel');
const TerminalPanel = lazy(() =>
  loadTerminalPanel().then((m) => ({ default: m.TerminalPanel }))
);
const AgentPanel = lazy(() =>
  import('./components/AgentPanel').then((m) => ({ default: m.AgentPanel }))
);
const loadQuickOpen = () => import('./components/QuickOpen');
const QuickOpen = lazy(() => loadQuickOpen().then((m) => ({ default: m.QuickOpen })));
// Image / media / hex viewers: own chunk, fetched the first time a non-text file opens.
const FileViewer = lazy(() => import('./components/FileViewer'));
// Preload the default workbench panes right away and QuickOpen once idle.
if (typeof window !== 'undefined') {
  void loadTerminalPanel();
  void loadDiffViewer();
  const warm = () => void loadQuickOpen();
  if ('requestIdleCallback' in window) window.requestIdleCallback(warm, { timeout: 3000 });
  else setTimeout(warm, 1500);
}

/** Cap on cached file/diff text held in JS memory (chars, roughly bytes for source code). */
const CACHE_BYTE_BUDGET = 12 * 1024 * 1024;

/** Evict least-recently-inserted entries until the total size fits the budget (keeps the newest). */
function trimToBudget<V>(map: Map<string, V>, sizeOf: (v: V) => number, budget = CACHE_BYTE_BUDGET) {
  let total = 0;
  for (const v of map.values()) total += sizeOf(v);
  while (total > budget && map.size > 1) {
    const oldest = map.keys().next().value as string;
    total -= sizeOf(map.get(oldest) as V);
    map.delete(oldest);
  }
}

const ZOOM_MIN = 0.7;
const ZOOM_MAX = 2.0;
const ZOOM_STEP = 0.1;
const GIT_STATE_LABEL: Record<NonNullable<GitStatusRes['state']>, string> = {
  rebase: 'Rebasing',
  merge: 'Merging',
  'cherry-pick': 'Cherry-picking',
  revert: 'Reverting',
};
const REPEATABLE = new Set<ActionId>(['zoomIn', 'zoomOut', 'nextTab', 'prevTab']);
/** Minimum time between automatic follow-edits tab switches. */
const FOLLOW_SWITCH_DWELL_MS = 700;
/** Dirty files whose current text is captured up front as their pre-agent snapshot. */
const SEED_SNAPSHOT_LIMIT = 40;

function clampZoom(z: number): number {
  const rounded = Math.round(z * 10) / 10;
  return Math.max(ZOOM_MIN, Math.min(ZOOM_MAX, rounded));
}

export function App() {
  // Themes (built-in + custom imported VS Code themes)
  const [themes, setThemes] = useState<LiteTheme[]>(() => {
    try {
      const extra = localStorage.getItem('vireo-custom-themes');
      if (extra) return [...BUILTIN_THEMES, ...JSON.parse(extra)];
    } catch {
      // ignore
    }
    return BUILTIN_THEMES;
  });
  const [themeId, setThemeId] = useState<string>(
    () => localStorage.getItem('vireo-theme') || BUILTIN_THEMES[0].id
  );
  const activeTheme = themes.find((t) => t.id === themeId) || BUILTIN_THEMES[0];
  const themeGroups = useMemo(() => {
    const builtinIds = new Set(BUILTIN_THEMES.map((t) => t.id));
    const groups: { label: string; items: LiteTheme[] }[] = [
      { label: 'Dark', items: themes.filter((t) => builtinIds.has(t.id) && t.type === 'dark') },
      { label: 'Light', items: themes.filter((t) => builtinIds.has(t.id) && t.type === 'light') },
      { label: 'Imported', items: themes.filter((t) => !builtinIds.has(t.id)) },
    ];
    return groups.filter((g) => g.items.length > 0);
  }, [themes]);

  const themeMetaJson = (theme: LiteTheme) =>
    JSON.stringify({ type: theme.type, vars: theme.vars });

  const selectTheme = useCallback(
    (target: string | LiteTheme) => {
      const next =
        typeof target === 'string'
          ? themes.find((t) => t.id === target) || BUILTIN_THEMES[0]
          : target;
      setThemeId(next.id);
      setPrefs({
        'vireo-theme': next.id,
        'vireo-theme-meta': themeMetaJson(next),
      });
    },
    [themes]
  );

  useLayoutEffect(() => {
    applyTheme(activeTheme);
  }, [activeTheme]);

  // One-time backfill for browser/dev sessions that saved a theme only in localStorage.
  useEffect(() => {
    try {
      const storedTheme = localStorage.getItem('vireo-theme');
      if (storedTheme && !hasPersistedPref('vireo-theme')) {
        const entry: Record<string, string> = {
          'vireo-theme': activeTheme.id,
          'vireo-theme-meta': themeMetaJson(activeTheme),
        };
        const storedCustom = localStorage.getItem('vireo-custom-themes');
        if (storedCustom && !hasPersistedPref('vireo-custom-themes')) {
          entry['vireo-custom-themes'] = storedCustom;
        }
        setPrefs(entry);
      }
    } catch {
      // ignore
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Workspace & Git state (hydrated synchronously from inline bootstrap when available)
  const [workspace, setWorkspace] = useState<WorkspaceInfo>(
    () => getBootstrap()?.workspace ?? { path: '', name: 'Vireo' }
  );
  const [editingWs, setEditingWs] = useState(false);
  const [wsDraft, setWsDraft] = useState(() => getBootstrap()?.workspace?.path ?? '');
  const [gitStatus, setGitStatus] = useState<GitStatusRes | null>(null);
  const [fsVersion, setFsVersion] = useState(0);
  const [allFiles, setAllFiles] = useState<string[]>([]);
  const [tasks, setTasks] = useState<TaskItem[]>([]);
  const [projectDefaultTask, setProjectDefaultTask] = useState<string | null>(null);
  /** Task tabs whose process is still alive (status bar pill, Run menu running state). */
  const [liveTasks, setLiveTasks] = useState<LiveTask[]>([]);
  const liveTaskIds = useMemo(() => liveTasks.map((t) => t.taskId), [liveTasks]);
  const [focusTask, setFocusTask] = useState<{ taskId: string; n: number } | null>(null);
  const handleLiveTasksChange = useCallback((next: LiveTask[]) => {
    setLiveTasks((prev) =>
      prev.length === next.length && prev.every((t, i) => t.taskId === next[i].taskId && t.title === next[i].title)
        ? prev
        : next
    );
  }, []);
  const { prefs: taskPrefs, setPinned, recordRun, saveLocal, removeLocal } = useTaskPrefs(
    workspace.path
  );
  const [liveConnected, setLiveConnected] = useState(false);
  // Only surface a dropped watcher after a grace period, so startup and quick reconnects stay quiet.
  const [watcherLost, setWatcherLost] = useState(false);
  useEffect(() => {
    if (liveConnected) {
      setWatcherLost(false);
      return;
    }
    const t = window.setTimeout(() => setWatcherLost(true), 3000);
    return () => window.clearTimeout(t);
  }, [liveConnected]);

  // Native window state for the custom title bar (null = running in a browser)
  // `mac`: macOS draws native traffic lights over the left of the title bar instead of our buttons.
  // `fullscreen`: macOS hides those traffic lights in full screen, so their gutter goes too.
  const [nativeWindow, setNativeWindow] = useState<
    { maximized: boolean; mac: boolean; fullscreen: boolean } | null
  >(() => {
    const w = getBootstrap()?.window;
    if (!w) return null;
    return w.native
      ? { maximized: w.maximized, mac: w.platform === 'macos', fullscreen: !!w.fullscreen }
      : null;
  });
  const windowAction = useCallback(
    (action: 'state' | 'minimize' | 'toggle_maximize' | 'close' | 'drag') => {
      if (action === 'close') flushPrefs();
      api
        .windowControl(action)
        .then((res) =>
          setNativeWindow(
            res.native
              ? { maximized: res.maximized, mac: res.platform === 'macos', fullscreen: !!res.fullscreen }
              : null
          )
        )
        .catch(() => {});
    },
    []
  );

  // git/ssh credential prompts (SSH key passphrase, HTTPS password), answered one at a time.
  const [askpassQueue, setAskpassQueue] = useState<AskpassPrompt[]>([]);
  const answerAskpass = useCallback((id: string, value: string | null) => {
    setAskpassQueue((q) => q.filter((p) => p.id !== id));
    api.askpassAnswer(id, value).catch(() => {});
  }, []);
  useEffect(() => {
    // The webview can load before the backend stores the native window handle, so bootstrap may
    // wrongly say `native: false`. Re-query until the backend reports a native window (bounded:
    // a plain browser or server-only run never will).
    const retryTimers: number[] = [];
    if (!getBootstrap()?.window?.native) {
      windowAction('state');
      for (const ms of [150, 400, 1000, 2500]) {
        retryTimers.push(window.setTimeout(() => windowAction('state'), ms));
      }
    }
    let timer: number | undefined;
    const onResize = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => windowAction('state'), 120);
    };
    window.addEventListener('resize', onResize);
    return () => {
      window.removeEventListener('resize', onResize);
      window.clearTimeout(timer);
      retryTimers.forEach((t) => window.clearTimeout(t));
    };
  }, [windowAction]);

  const handleTitleBarMouseDown = (e: React.MouseEvent) => {
    if (!nativeWindow || e.button !== 0) return;
    const target = e.target as HTMLElement;
    if (target.closest('button, input, textarea, select, a, kbd, form, [data-no-drag]')) return;
    e.preventDefault();
    windowAction(e.detail === 2 ? 'toggle_maximize' : 'drag');
  };

  // Layout toggles & sizes
  const [showSidebar, setShowSidebar] = useState(true);
  const [showAgent, setShowAgent] = useState(false);
  const [showTerminal, setShowTerminal] = useState(true);
  const [sidebarTab, setSidebarTab] = useState<SidebarTab>('changes');
  // Preferred (user-chosen, persisted) sizes. What is rendered is derived below from the
  // measured workbench so a small window never destroys the stored layout.
  const [storedLayout] = useState(loadLayout);
  const [sidebarWidth, setSidebarWidth] = useState(storedLayout.sidebarWidth);
  const [agentWidth, setAgentWidth] = useState(storedLayout.agentWidth);
  const [terminalHeight, setTerminalHeight] = useState(storedLayout.terminalHeight);
  const [terminalMaximized, setTerminalMaximized] = useState(false);
  const [launcherSignal, setLauncherSignal] = useState(0);
  const [newShellSignal, setNewShellSignal] = useState(0);
  const [newShellCwd, setNewShellCwd] = useState('');
  const [panelPriority, setPanelPriority] = useState<PanelSide>('sidebar');
  const [workbenchSize, setWorkbenchSize] = useState({ w: 0, h: 0 });
  const workbenchRef = useRef<HTMLDivElement>(null);
  const [graphSelectedHash, setGraphSelectedHash] = useState<string | null>(null);

  // Zoom (persisted, synced to native Tauri WebView2 zoom with CSS fallback)
  const [zoom, setZoom] = useState<number>(() => {
    try {
      const saved = parseFloat(localStorage.getItem('vireo-zoom') || '1');
      if (Number.isFinite(saved)) return clampZoom(saved);
    } catch {
      // ignore
    }
    return 1.0;
  });

  // Menus & modals
  const [showThemeMenu, setShowThemeMenu] = useState(false);
  const [showRunMenu, setShowRunMenu] = useState(false);

  // Dismiss the theme menu on outside click or Escape.
  useEffect(() => {
    if (!showThemeMenu) return;
    const onDown = (e: MouseEvent) => {
      const el = e.target as HTMLElement | null;
      if (el?.closest?.('[data-theme-menu],[data-theme-toggle]')) return;
      setShowThemeMenu(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setShowThemeMenu(false);
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [showThemeMenu]);
  const [quickOpenVisible, setQuickOpenVisible] = useState(false);
  const [toast, setToast] = useState<ToastData | null>(null);

  // Tabs & Active content
  const [tabs, setTabs] = useState<OpenTab[]>([]);
  const [activeTabId, setActiveTabId] = useState<string | null>(null);
  const [tabMenu, setTabMenu] = useState<{ x: number; y: number; tabId: string } | null>(null);
  const [diffData, setDiffData] = useState<GitDiffRes | null>(null);
  const [diffLoading, setDiffLoading] = useState(false);
  const [fileData, setFileData] = useState<{
    path: string;
    content: string;
    binary: boolean;
    size?: number;
    /** Disk mtime (ms): versions raw URLs for the image / media / hex viewers. */
    mtime?: number;
  } | null>(null);

  // Live agent edits (driven by the file watcher, so it works for any agent or tool)
  const [followEdits, setFollowEdits] = useState<boolean>(() => {
    try {
      return localStorage.getItem('vireo-follow-edits') !== '0';
    } catch {
      return true;
    }
  });
  const [liveEdits, setLiveEdits] = useState<
    Array<{ path: string; adds: number; dels: number; at: number }>
  >([]);
  const [pillVisible, setPillVisible] = useState(false);
  const [pausedJump, setPausedJump] = useState<string | null>(null);
  const [liveFlash, setLiveFlash] = useState<{
    path: string;
    key: number;
    /** 1-based new-side lines the edit added. */
    ranges: Array<{ from: number; to: number }>;
    /** New-side line where the edit is (valid for pure deletions too). */
    anchor: number;
    /** The user asked to see it: scroll even when not following / busy. */
    reveal?: boolean;
    /** File text (LF) right after the edit: the editor waits until it shows exactly this. */
    text?: string;
  } | null>(null);
  /** path -> pulse key; drives the short green pulse on tabs and explorer rows. */
  const [tabPulse, setTabPulse] = useState<Record<string, number>>({});
  /** path -> content before the agent's unreviewed edits (drives inline Keep / Undo). */
  const [review, setReview] = useState<Record<string, string>>({});
  const [pillDismissed, setPillDismissed] = useState(false);
  const [undoConfirm, setUndoConfirm] = useState(false);
  const userActivityRef = useRef(0);
  /** Last loaded content per tab, shown instantly on switch while a fresh copy loads. */
  const contentCacheRef = useRef(
    new Map<
      string,
      {
        diff?: GitDiffRes;
        file?: { path: string; content: string; binary: boolean; size?: number; mtime?: number };
      }
    >()
  );
  const activeTabIdRef = useRef<string | null>(null);
  const reviewRef = useRef<Record<string, string>>({});
  const editorDirtyRef = useRef(false);
  /** Last known on-disk content per path; the baseline for "what did the agent just change". */
  const snapshotsRef = useRef<Map<string, string>>(new Map());
  const inflightRef = useRef<Set<string>>(new Set());
  const selfWriteRef = useRef<{ all: number; paths: Map<string, number> }>({
    all: 0,
    paths: new Map(),
  });
  const fsChainRef = useRef<Promise<void>>(Promise.resolve());
  const fsChangedRef = useRef<(paths: string[], dirtyBefore: Set<string>) => void>(() => {});
  const flashKeyRef = useRef(0);
  /** path -> where the agent's latest edit to it is, so revisiting the file lands on it. */
  const lastEditRef = useRef<Map<string, { ranges: Array<{ from: number; to: number }>; anchor: number }>>(
    new Map()
  );
  /** Follow-edits tab switching is rate limited so a multi-file burst doesn't strobe the editor. */
  const followSwitchRef = useRef<{ at: number; timer: number; path: string | null }>({
    at: 0,
    timer: 0,
    path: null,
  });
  /**
   * Files that were already dirty when first seen (path -> when their text was captured as the
   * pre-agent snapshot). Without this, the first agent edit to such a file falls back to git HEAD
   * as "before" and paints the user's own uncommitted work as agent changes.
   */
  const seededRef = useRef<Map<string, number>>(new Map());
  const pillTimerRef = useRef<number | undefined>(undefined);
  const tabsRef = useRef<OpenTab[]>([]);
  /** Recently closed tabs (newest last) for "Reopen Closed Tab". */
  const closedTabsRef = useRef<OpenTab[]>([]);
  const actionsRef = useRef<Partial<Record<ActionId, () => void>>>({});
  useKeybindings(); // re-render so tooltips follow rebinding
  const gitStatusRef = useRef<GitStatusRes | null>(null);
  /**
   * Single-flight `git status` coordinator with trailing-edge rerun:
   * at most one `/api/git/status` request is in flight at a time, and any refresh requested
   * while one is active triggers one follow-up fetch immediately after so no update is ever lost.
   */
  const gitFetchRef = useRef<{
    seq: number;
    applied: number;
    startedAt: number;
    inFlight: Promise<void> | null;
    rerunNeeded: boolean;
    nextWaiters: Array<() => void>;
  }>({
    seq: 0,
    applied: 0,
    startedAt: 0,
    inFlight: null,
    rerunNeeded: false,
    nextWaiters: [],
  });
  /** When the watcher last reported each path changed (normalized); see the prune effect below. */
  const editedAtRef = useRef<Map<string, number>>(new Map());
  const followRef = useRef(followEdits);

  /** Our own writes (save, discard, revert) must not be announced as agent edits. */
  const markSelfWrite = useCallback((path: string | null) => {
    const now = Date.now();
    const until = now + 1500;
    if (path) {
      const marks = selfWriteRef.current.paths;
      for (const [p, t] of marks) if (t <= now) marks.delete(p);
      marks.set(path, until);
      snapshotsRef.current.delete(path);
    } else {
      selfWriteRef.current.all = until;
    }
  }, []);

  // Cross-panel triggers
  const [pendingCmd, setPendingCmd] = useState<PendingTaskCommand | null>(null);
  const [agentDraftAppend, setAgentDraftAppend] = useState<{
    id: number;
    text: string;
  } | null>(null);

  const themeFileInputRef = useRef<HTMLInputElement>(null);

  const toastSeq = useRef(0);
  const showToast = useCallback((msg: string, isError = false, action?: ToastAction) => {
    setToast({ id: ++toastSeq.current, msg, isError, action });
  }, []);

  const sameGitStatus = (a: GitStatusRes | null, b: GitStatusRes): boolean => {
    if (!a) return false;
    if (
      a.is_repo !== b.is_repo ||
      a.branch !== b.branch ||
      a.head_hash !== b.head_hash ||
      a.ahead !== b.ahead ||
      a.behind !== b.behind ||
      a.remote_url !== b.remote_url ||
      a.state !== b.state ||
      a.total_additions !== b.total_additions ||
      a.total_deletions !== b.total_deletions ||
      a.refs_fingerprint !== b.refs_fingerprint ||
      a.files.length !== b.files.length ||
      a.stashes.length !== b.stashes.length ||
      a.checkpoints.length !== b.checkpoints.length
    ) {
      return false;
    }
    for (let i = 0; i < a.files.length; i++) {
      const af = a.files[i];
      const bf = b.files[i];
      if (
        af.path !== bf.path ||
        af.index_status !== bf.index_status ||
        af.worktree_status !== bf.worktree_status ||
        af.staged !== bf.staged ||
        af.unstaged !== bf.unstaged ||
        af.untracked !== bf.untracked ||
        af.additions !== bf.additions ||
        af.deletions !== bf.deletions
      ) {
        return false;
      }
    }
    for (let i = 0; i < a.stashes.length; i++) {
      if (
        a.stashes[i].index !== b.stashes[i].index ||
        a.stashes[i].message !== b.stashes[i].message ||
        a.stashes[i].date !== b.stashes[i].date
      ) {
        return false;
      }
    }
    for (let i = 0; i < a.checkpoints.length; i++) {
      if (
        a.checkpoints[i].id !== b.checkpoints[i].id ||
        a.checkpoints[i].redo_files !== b.checkpoints[i].redo_files
      ) {
        return false;
      }
    }
    return true;
  };

  const needInitialAutoOpenRef = useRef(true);

  const refreshGit = useCallback((): Promise<void> => {
    const f = gitFetchRef.current;

    const runOne = async (retries: number): Promise<void> => {
      const seq = ++f.seq;
      const startedAt = Date.now();
      try {
        const status = await api.gitStatus();
        if (seq < f.applied) return;
        f.applied = seq;
        f.startedAt = startedAt;
        setGitStatus((prev) => (sameGitStatus(prev, status) ? prev : status));
        if (needInitialAutoOpenRef.current) {
          needInitialAutoOpenRef.current = false;
          if (status.files.length > 0) {
            setTabs((prev) => {
              if (prev.length === 0) {
                const first = status.files[0];
                setActiveTabId(first.path);
                return [
                  {
                    id: first.path,
                    path: first.path,
                    mode: 'diff',
                    staged: first.staged && !first.unstaged,
                  },
                ];
              }
              return prev;
            });
          }
        }
      } catch {
        // Transient lock (503) or backend busy: retry shortly unless a newer request is queued.
        if (retries > 0 && !f.rerunNeeded) {
          await new Promise<void>((r) => window.setTimeout(r, 250));
          if (f.seq === seq && !f.rerunNeeded) {
            await runOne(retries - 1);
          }
        }
      }
    };

    if (f.inFlight) {
      f.rerunNeeded = true;
      return new Promise<void>((resolve) => {
        f.nextWaiters.push(resolve);
      });
    }

    const drain = async () => {
      try {
        await runOne(3);
        while (f.rerunNeeded) {
          f.rerunNeeded = false;
          const batchWaiters = f.nextWaiters.splice(0, f.nextWaiters.length);
          await runOne(3);
          for (const resolve of batchWaiters) resolve();
        }
      } finally {
        f.inFlight = null;
        const leftover = f.nextWaiters.splice(0, f.nextWaiters.length);
        for (const resolve of leftover) resolve();
      }
    };

    const p = drain();
    f.inFlight = p;
    return p;
  }, []);

  const initialBootUsedRef = useRef(false);
  const loadWorkspaceData = useCallback(async () => {
    try {
      let current: WorkspaceInfo | undefined;
      if (!initialBootUsedRef.current) {
        initialBootUsedRef.current = true;
        current = getBootstrap()?.workspace;
      }
      if (!current) {
        current = await api.getWorkspace();
      }
      setWorkspace(current);
      setWsDraft(current.path);
      if (!current.path) {
        // No folder is open yet: show the empty shell and wait for the user to open one.
        return;
      }
      needInitialAutoOpenRef.current = true;
      // Load Git status immediately via the single-flight coordinator so the sidebar and first
      // diff tab render without waiting for full-tree file listing or task discovery.
      await refreshGit();

      // Fetch file list (for Quick Open / @file) and tasks (for Run menu) without blocking main UI.
      api
        .listFiles()
        .then(setAllFiles)
        .catch(() => {});
      api
        .getTasks()
        .then((taskList) => {
          setTasks(taskList.tasks);
          setProjectDefaultTask(taskList.default_task);
        })
        .catch(() => {});
    } catch (e: unknown) {
      showToast(e instanceof Error ? e.message : 'Failed to load workspace', true);
    }
  }, [refreshGit, showToast]);

  useEffect(() => {
    loadWorkspaceData();
  }, [loadWorkspaceData]);

  // Active tab loader
  const activeTab = tabs.find((t) => t.id === activeTabId) || null;

  activeTabIdRef.current = activeTabId;

  /** Store a tab's freshly loaded content (LRU, bounded by count and total size). */
  const rememberContent = useCallback(
    (id: string, patch: { diff?: GitDiffRes; file?: { path: string; content: string; binary: boolean } }) => {
      const cache = contentCacheRef.current;
      const prev = cache.get(id);
      cache.delete(id);
      cache.set(id, { ...prev, ...patch });
      while (cache.size > 30) cache.delete(cache.keys().next().value as string);
      trimToBudget(
        cache,
        (c) =>
          (c.diff ? c.diff.original.length + c.diff.modified.length + (c.diff.patch?.length ?? 0) : 0) +
          (c.file?.content.length ?? 0)
      );
    },
    []
  );

  const reloadActiveContent = useCallback(async () => {
    if (!activeTab) {
      setDiffData(null);
      setFileData(null);
      return;
    }
    if (
      activeTab.mode === 'graph' ||
      activeTab.mode === 'settings' ||
      activeTab.mode === 'shortcuts' ||
      activeTab.mode === 'release' ||
      activeTab.mode === 'merge'
    ) {
      return;
    }
    const id = activeTab.id;
    const cache = contentCacheRef.current;
    const isCurrent = () => activeTabIdRef.current === id;
    const remember = (patch: { diff?: GitDiffRes; file?: { path: string; content: string; binary: boolean } }) =>
      rememberContent(id, patch);
    const sameDiff = (a: GitDiffRes | null, b: GitDiffRes) =>
      !!a &&
      a.path === b.path &&
      a.staged === b.staged &&
      a.binary === b.binary &&
      !!a.too_large === !!b.too_large &&
      a.modified === b.modified &&
      a.original === b.original &&
      JSON.stringify(a.blobs) === JSON.stringify(b.blobs);

    let loadDiff: (() => Promise<GitDiffRes>) | null = null;
    if (activeTab.mode === 'diff') {
      loadDiff = () => api.gitDiff(activeTab.path, !!activeTab.staged);
    } else if (activeTab.mode === 'commit-diff' && activeTab.commitHash) {
      const hash = activeTab.commitHash;
      loadDiff = () => api.gitCommitDiff(hash, activeTab.path, activeTab.oldPath);
    } else if (activeTab.mode === 'compare-diff' && activeTab.commitHash) {
      const hash = activeTab.commitHash;
      loadDiff = () => api.gitCompareDiff(hash, activeTab.path, activeTab.oldPath);
    }

    if (loadDiff) {
      // Cached copy is already on screen: revalidate silently, no loading flash.
      if (!cache.get(id)?.diff) setDiffLoading(true);
      try {
        const d = await loadDiff();
        if (
          activeTab.mode === 'diff' &&
          !d.binary &&
          !d.too_large &&
          !activeTab.staged &&
          !snapshotsRef.current.has(activeTab.path) &&
          !inflightRef.current.has(activeTab.path)
        ) {
          snapshotsRef.current.set(activeTab.path, d.modified);
        }
        remember({ diff: d });
        // Keep the same object when nothing changed so the viewer does no recompute.
        if (isCurrent()) setDiffData((prev) => (sameDiff(prev, d) ? prev : d));
      } catch {
        if (isCurrent()) setDiffData(null);
      } finally {
        if (isCurrent()) setDiffLoading(false);
      }
    } else {
      try {
        const f = await api.readFile(activeTab.path);
        if (
          !f.binary &&
          !snapshotsRef.current.has(activeTab.path) &&
          !inflightRef.current.has(activeTab.path)
        ) {
          snapshotsRef.current.set(activeTab.path, f.content);
        }
        const fd = { path: activeTab.path, content: f.content, binary: f.binary, size: f.size, mtime: f.mtime };
        remember({ file: fd });
        if (isCurrent()) {
          setFileData((prev) =>
            prev &&
            prev.path === fd.path &&
            prev.content === fd.content &&
            prev.binary === fd.binary &&
            prev.mtime === fd.mtime
              ? prev
              : fd
          );
        }
      } catch {
        if (isCurrent()) setFileData(null);
      }
    }
  }, [activeTab, rememberContent]);

  // Switching tabs: paint the cached content immediately (before the browser paints), then revalidate.
  useLayoutEffect(() => {
    const c = activeTabId ? contentCacheRef.current.get(activeTabId) : undefined;
    setDiffData(c?.diff ?? null);
    setFileData(c?.file ?? null);
    const diffMode =
      activeTab?.mode === 'diff' || activeTab?.mode === 'commit-diff' || activeTab?.mode === 'compare-diff';
    setDiffLoading(diffMode && !c?.diff);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeTabId, activeTab?.mode]);

  useEffect(() => {
    reloadActiveContent();
  }, [reloadActiveContent]);

  const reloadActiveContentRef = useRef(reloadActiveContent);
  useEffect(() => {
    reloadActiveContentRef.current = reloadActiveContent;
  }, [reloadActiveContent]);

  // Apply zoom to native Tauri WebView2 (or fallback to CSS zoom in browser mode)
  const lastSavedZoomRef = useRef(zoom);
  const initialZoomMountRef = useRef(true);
  useEffect(() => {
    if (initialZoomMountRef.current) {
      initialZoomMountRef.current = false;
      if (zoom === 1) return;
    }
    let cancelled = false;
    if (lastSavedZoomRef.current !== zoom) {
      lastSavedZoomRef.current = zoom;
      setPref('vireo-zoom', String(zoom));
    }
    api
      .setWindowZoom(zoom)
      .then((res) => {
        if (cancelled) return;
        if (res.native) {
          document.documentElement.style.zoom = '';
        } else {
          document.documentElement.style.zoom = String(zoom);
        }
        requestAnimationFrame(() => window.dispatchEvent(new Event('resize')));
      })
      .catch(() => {
        if (cancelled) return;
        document.documentElement.style.zoom = String(zoom);
        requestAnimationFrame(() => window.dispatchEvent(new Event('resize')));
      });
    return () => {
      cancelled = true;
    };
  }, [zoom]);

  const adjustZoom = useCallback(
    (nextOrFn: number | ((cur: number) => number)) => {
      setZoom((cur) => {
        const next = clampZoom(typeof nextOrFn === 'function' ? nextOrFn(cur) : nextOrFn);
        if (next !== cur) {
          showToast(`Zoom ${Math.round(next * 100)}%`);
        }
        return next;
      });
    },
    [showToast]
  );

  const refreshTasks = useCallback(() => {
    api
      .getTasks()
      .then((res) => {
        setTasks(res.tasks);
        setProjectDefaultTask(res.default_task);
      })
      .catch(() => {});
  }, []);
  const refreshTasksRef = useRef(refreshTasks);
  refreshTasksRef.current = refreshTasks;

  // Live file-watcher WebSocket so diffs auto-refresh as agents code!
  useEffect(() => {
    let closed = false;
    let sock: WebSocket | null = null;
    let timer: number | undefined;

    // Bursts of file events (builds, installs, multi-file agent edits) are coalesced into one
    // refresh, and a hidden window defers it until it is visible again.
    const pendingPaths = new Set<string>();
    let coarse = false; // some batch said "something changed" without listing paths
    let dirty = false;
    let flushTimer = 0;
    let firstAt = 0;
    const flush = () => {
      flushTimer = 0;
      firstAt = 0;
      if (!dirty || closed) return;
      if (document.hidden) return; // resumed by onVisible
      dirty = false;
      const paths = coarse ? [] : Array.from(pendingPaths);
      pendingPaths.clear();
      coarse = false;

      const isGitMetaOnly =
        paths.length > 0 &&
        paths.every((p) => p.startsWith('.git/') || p.startsWith('git:'));
      const affectsOpenContent =
        !isGitMetaOnly ||
        paths.some(
          (p) =>
            p === '.git/index' ||
            p === '.git/HEAD' ||
            p === 'git:stage' ||
            p === 'git:unstage' ||
            p === 'git:commit' ||
            p === 'git:checkout' ||
            p === 'git:merge' ||
            p === 'git:reset' ||
            p === 'git:pull' ||
            p === 'git:stash' ||
            p === 'git:cherry-pick' ||
            p === 'git:revert' ||
            p === 'git:apply-patch' ||
            p === 'git:discard-all'
        );

      if (!isGitMetaOnly) {
        fsChangedRef.current(paths, new Set(gitStatusRef.current?.files.map((f) => f.path) ?? []));
        if (paths.length === 0 || paths.some((p) => TASK_SOURCE_RE.test(p))) {
          refreshTasksRef.current();
        }
        setFsVersion((v) => v + 1);
      }
      void refreshGit();
      if (affectsOpenContent) {
        reloadActiveContentRef.current();
      }
    };
    const scheduleFlush = () => {
      const now = Date.now();
      if (!firstAt) firstAt = now;
      window.clearTimeout(flushTimer);
      // The backend watcher already debounces; this only merges back-to-back messages (watcher
      // batch + tool notification). Trailing 40 ms, never later than 250 ms after the first.
      flushTimer = window.setTimeout(flush, Math.max(0, Math.min(40, firstAt + 250 - now)));
    };
    const onVisible = () => {
      if (!document.hidden && dirty) scheduleFlush();
    };
    document.addEventListener('visibilitychange', onVisible);
    const onFocus = () => refreshGit();
    window.addEventListener('focus', onFocus);

    let connectedOnce = false;
    const connect = () => {
      if (closed) return;
      sock = new WebSocket(wsUrl('/ws/events'));
      sock.onopen = () => {
        setLiveConnected(true);
        if (connectedOnce) {
          // Events sent while the socket was down are lost: resync.
          refreshGit();
          api
            .askpassPending()
            .then(setAskpassQueue)
            .catch(() => {});
          setFsVersion((v) => v + 1);
        }
        connectedOnce = true;
      };
      sock.onclose = () => {
        setLiveConnected(false);
        if (!closed) {
          timer = window.setTimeout(connect, 2000);
        }
      };
      sock.onmessage = (ev) => {
        try {
          const data = JSON.parse(ev.data);
          if (data.type === 'fs_changed') {
            const paths: string[] = Array.isArray(data.paths) ? data.paths : [];
            if (paths.length === 0) coarse = true;
            else for (const p of paths) pendingPaths.add(p);
            dirty = true;
            scheduleFlush();
          } else if (data.type === 'workspace_switched') {
            snapshotsRef.current.clear();
            contentCacheRef.current.clear();
            setLiveEdits([]);
            setReview({});
            setPillDismissed(false);
            setTabPulse({});
            setPausedJump(null);
            setLiveFlash(null);
            lastEditRef.current.clear();
            seededRef.current.clear();
            window.clearTimeout(followSwitchRef.current.timer);
            followSwitchRef.current.path = null;
            setPillVisible(false);
            setTabs([]);
      closedTabsRef.current = [];
            setActiveTabId(null);
            loadWorkspaceData();
          } else if (data.type === 'checkpoint_created') {
            refreshGit();
          } else if (data.type === 'askpass_prompt') {
            const prompt: AskpassPrompt = { id: data.id, prompt: data.prompt, secret: !!data.secret };
            setAskpassQueue((q) => (q.some((p) => p.id === prompt.id) ? q : [...q, prompt]));
          } else if (data.type === 'askpass_closed') {
            setAskpassQueue((q) => q.filter((p) => p.id !== data.id));
          }
        } catch {
          // ignore
        }
      };
    };

    connect();
    return () => {
      closed = true;
      if (timer) clearTimeout(timer);
      window.clearTimeout(flushTimer);
      document.removeEventListener('visibilitychange', onVisible);
      window.removeEventListener('focus', onFocus);
      sock?.close();
    };
  }, [refreshGit, loadWorkspaceData]);

  // Background remote sync check: a cheap `ls-remote` compare (full fetch only when remote
  // heads differ). Polls fast (20 s) for 5 min after focus or a detected change, else 90 s;
  // hidden windows don't poll and a refocus checks immediately.
  useEffect(() => {
    const FAST = 20_000;
    const SLOW = 90_000;
    const ACTIVE_FOR = 5 * 60_000;
    let lastActive = Date.now();
    let lastRun = 0;
    let running = false;
    let timer = 0;
    let closed = false;
    const run = async () => {
      const s = gitStatusRef.current;
      if (running || document.hidden || !s?.is_repo || !s.remote_url || gitWriteActive()) return;
      if (Date.now() - lastRun < 10_000) return;
      running = true;
      lastRun = Date.now();
      try {
        const r = await api.gitAutoFetch();
        if (r.changed) {
          lastActive = Date.now();
          void refreshGit();
        }
      } catch {
        // offline / backend busy: try again next tick
      } finally {
        running = false;
      }
    };
    const schedule = () => {
      if (closed) return;
      const delay = Date.now() - lastActive < ACTIVE_FOR ? FAST : SLOW;
      timer = window.setTimeout(async () => {
        await run();
        schedule();
      }, delay);
    };
    const wake = () => {
      if (document.hidden) return;
      lastActive = Date.now();
      void run();
    };
    document.addEventListener('visibilitychange', wake);
    window.addEventListener('focus', wake);
    const first = window.setTimeout(() => void run(), 3_000);
    schedule();
    return () => {
      closed = true;
      window.clearTimeout(timer);
      window.clearTimeout(first);
      document.removeEventListener('visibilitychange', wake);
      window.removeEventListener('focus', wake);
    };
  }, [refreshGit]);

  // Global keyboard shortcuts (bindings come from ./keybindings; handlers are in `actionsRef`).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const inTerminal = isTerminalEvent(e);
      if (!inTerminal) {
        const slot = tabSlotFromEvent(e);
        if (slot !== null) {
          const list = tabsRef.current;
          if (list.length === 0) return;
          e.preventDefault();
          e.stopPropagation();
          setActiveTabId(list[slot === 8 ? list.length - 1 : Math.min(slot, list.length - 1)].id);
          return;
        }
      }
      const def = findAction(e);
      if (!def) return;
      if (inTerminal && !canRunInTerminal(e, def)) return;
      const run = actionsRef.current[def.id];
      if (!run) return;
      e.preventDefault();
      e.stopPropagation();
      // Holding a key must not flicker toggles; zoom and tab cycling may repeat.
      if (e.repeat && !REPEATABLE.has(def.id)) return;
      run();
    };

    const onWheel = (e: WheelEvent) => {
      if (!(e.ctrlKey || e.metaKey)) return;
      e.preventDefault();
      adjustZoom((z) => z + (e.deltaY < 0 ? ZOOM_STEP : -ZOOM_STEP));
    };

    window.addEventListener('keydown', onKey, { capture: true });
    window.addEventListener('wheel', onWheel, { passive: false, capture: true });
    return () => {
      window.removeEventListener('keydown', onKey, { capture: true });
      window.removeEventListener('wheel', onWheel, { capture: true });
    };
  }, [adjustZoom]);

  const openDiff = useCallback((path: string, staged = false) => {
    // A conflicted file has no meaningful diff: open the merge editor for it instead.
    const mode = gitStatusRef.current?.files.some((f) => f.path === path && f.conflicted) ? 'merge' : 'diff';
    setTabs((prev) => {
      const existing = prev.find((t) => t.id === path);
      if (existing) {
        return prev.map((t) => (t.id === path ? { ...t, mode, staged } : t));
      }
      return [...prev, { id: path, path, mode, staged }];
    });
    setActiveTabId(path);
  }, []);

  const openFile = useCallback((path: string, line?: number, col?: number, colEnd?: number) => {
    const jumpKey = Date.now();
    setTabs((prev) => {
      const existing = prev.find((t) => t.id === path);
      if (existing) {
        return prev.map((t) =>
          t.id === path ? { ...t, mode: 'code', line, col, colEnd, jumpKey } : t
        );
      }
      return [...prev, { id: path, path, mode: 'code', line, col, colEnd, jumpKey }];
    });
    setActiveTabId(path);
  }, []);

  tabsRef.current = tabs;
  reviewRef.current = review;
  gitStatusRef.current = gitStatus;
  followRef.current = followEdits;

  /** Glow + scroll to the agent's latest edit in `path` (for "Show latest" / edits-bar clicks). */
  const revealEdit = useCallback((path: string) => {
    const e = lastEditRef.current.get(path);
    if (!e) return;
    const key = ++flashKeyRef.current;
    setLiveFlash({ path, key, ranges: e.ranges, anchor: e.anchor, reveal: true });
    window.setTimeout(() => setLiveFlash((f) => (f?.key === key ? null : f)), 2500);
  }, []);

  /** Bring `path` up in a view that shows working-tree agent edits (inline review or unstaged diff). */
  const focusPath = useCallback(
    (path: string, reveal = false) => {
      const existing = tabsRef.current.find(
        (t) => t.path === path && (t.mode === 'diff' || t.mode === 'code')
      );
      // A staged diff shows the index, not the agent's working-tree edits, and gets no highlights.
      if (existing?.mode === 'diff' && existing.staged) openDiff(path, false);
      else if (existing) setActiveTabId(existing.id);
      else openFile(path);
      setPausedJump(null);
      if (reveal) revealEdit(path);
    },
    [openDiff, openFile, revealEdit]
  );
  const focusAndReveal = useCallback((path: string) => focusPath(path, true), [focusPath]);

  // Watcher batch -> "what did the agent just change?" (works for any agent, CLI or built-in).
  fsChangedRef.current = (paths: string[], dirtyBefore: Set<string>) => {
    // Pull/checkout/stash/reset rewrite files too; that is git, not the agent.
    const fromGit = gitWriteActive();
    const lock =
      /(^|\/)(package-lock\.json|yarn\.lock|pnpm-lock\.yaml|Cargo\.lock|bun\.lockb?|composer\.lock|poetry\.lock|Gemfile\.lock)$/;
    let files = paths
      .map((p) => (p || '').replace(/\\/g, '/').replace(/^\.\//, ''))
      // `cmd` / `cli` / `ast` are tool notifications without a path (the watcher reports the files).
      .filter(
        (p) =>
          p &&
          !p.includes(':') &&
          !p.startsWith('.git/') &&
          p !== 'cmd' &&
          p !== 'cli' &&
          p !== 'ast' &&
          !p.endsWith('/')
      );
    const source = files.filter((p) => !lock.test(p));
    if (source.length) files = source;
    // Paths arrive oldest-first; keep the most recent ones (the last is the one to follow).
    files = files.slice(-24);
    if (!files.length) return;
    // Stamped before the follow-up `git status` starts, so a status that began earlier (and may
    // not list this file yet) can never prune its review state.
    const editedAt = Date.now();
    files.forEach((p) => {
      inflightRef.current.add(p);
      editedAtRef.current.set(p, editedAt);
    });
    while (editedAtRef.current.size > 500) {
      editedAtRef.current.delete(editedAtRef.current.keys().next().value as string);
    }

    const run = async () => {
      const results: Array<{
        path: string;
        adds: number;
        dels: number;
        ranges: Array<{ from: number; to: number }>;
        /** First changed new-side line (also set for pure deletions, which have no ranges). */
        anchor: number;
        textLf: string;
        /** Content before this edit, or null when it is not a trustworthy review baseline. */
        baseline: string | null;
        /** Net change vs the review baseline (what the sidebar shows), when a baseline is known. */
        total: { adds: number; dels: number } | null;
      }> = [];
      const currents = new Map<string, string>();
      // Read the whole batch at once (it can be 24 files) instead of one round-trip after another.
      const reads = await Promise.all(files.map((p) => api.readFile(p).catch(() => null)));
      for (const [i, path] of files.entries()) {
        const f = reads[i];
        if (!f || f.binary || f.size > 1_500_000) {
          snapshotsRef.current.delete(path);
          continue;
        }
        const cur = f.content;
        currents.set(path, cur);
        const seededAt = seededRef.current.get(path);
        if (seededAt !== undefined && Date.now() - seededAt < 2500 && snapshotsRef.current.get(path) === cur) {
          // The up-front snapshot was read after this very write (it raced the watcher batch):
          // it is not a "before" state.
          snapshotsRef.current.delete(path);
        }
        let prev = snapshotsRef.current.get(path);
        // Baseline taken from git HEAD is only a valid "before the agent" state if the file was clean.
        let trusted = prev !== undefined || !dirtyBefore.has(path);
        if (prev === undefined) {
          try {
            const d = await api.gitDiff(path, false);
            if (!d.binary && !d.too_large) prev = d.original;
          } catch {
            // not in a repo: no baseline
          }
        }
        const snaps = snapshotsRef.current;
        snaps.delete(path);
        snaps.set(path, cur);
        while (snaps.size > 40) snaps.delete(snaps.keys().next().value as string);
        trimToBudget(snaps, (t) => t.length);
        if (prev === undefined || prev === cur) continue;

        // CRLF vs LF must not look like a whole-file rewrite (git stores LF, the working tree is CRLF).
        const lf = (t: string) => t.replace(/\r\n/g, '\n');
        let adds = 0;
        let dels = 0;
        let line = 0;
        let anchor = 0;
        const ranges: Array<{ from: number; to: number }> = [];
        const curLf = lf(cur);
        for (const part of diffLines(lf(prev), curLf)) {
          const n = part.count ?? 0;
          if ((part.added || part.removed) && n > 0 && !anchor) anchor = line + 1;
          if (part.added) {
            adds += n;
            if (n > 0) ranges.push({ from: line + 1, to: line + n });
            line += n;
          } else if (part.removed) {
            dels += n;
          } else {
            line += n;
          }
        }
        // A deletion at the end of the file sits after the last line: clamp into the document.
        const nl = (curLf.match(/\n/g) ?? []).length;
        const lastLine = Math.max(1, curLf.endsWith('\n') ? nl : nl + 1);
        anchor = Math.min(Math.max(1, anchor), lastLine);
        if (adds || dels) {
          const eolMatched =
            cur.includes('\r\n') && !prev.includes('\r\n') ? prev.replace(/\n/g, '\r\n') : prev;
          const base = reviewRef.current[path] ?? (trusted ? prev : null);
          let total: { adds: number; dels: number } | null = null;
          if (base !== null) {
            if (base === prev) {
              // First edit of the file: same diff as above, don't run Myers over it twice.
              total = { adds, dels };
            } else {
              total = { adds: 0, dels: 0 };
              for (const part of diffLines(lf(base), lf(cur))) {
                if (part.added) total.adds += part.count ?? 0;
                else if (part.removed) total.dels += part.count ?? 0;
              }
            }
          }
          results.push({ path, adds, dels, ranges, anchor, textLf: curLf, baseline: trusted ? eolMatched : null, total });
        }
      }

      // Files whose content is back to their review baseline are no longer pending.
      const norm = (t: string) => t.replace(/\r\n?/g, '\n');
      setReview((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const [p, c] of currents) {
          if (next[p] !== undefined && norm(next[p]) === norm(c)) {
            delete next[p];
            changed = true;
          }
        }
        return changed ? next : prev;
      });

      // Fresh text for the edited files' tabs, so switching to one paints the new content at once
      // (no '' placeholder, no second read) and its inline review lines up with it.
      const cacheText = (p: string) => {
        const c = currents.get(p);
        if (c !== undefined) rememberContent(p, { file: { path: p, content: c, binary: false } });
      };
      for (const p of currents.keys()) if (tabsRef.current.some((t) => t.id === p)) cacheText(p);

      const sup = selfWriteRef.current;
      const now = Date.now();
      const ui =
        fromGit || gitWriteActive()
          ? []
          : results.filter((r) => !(sup.all > now || (sup.paths.get(r.path) ?? 0) > now));
      if (!ui.length) return;
      for (const r of ui) {
        lastEditRef.current.delete(r.path);
        lastEditRef.current.set(r.path, { ranges: r.ranges, anchor: r.anchor });
      }
      while (lastEditRef.current.size > 200) {
        lastEditRef.current.delete(lastEditRef.current.keys().next().value as string);
      }

      setPillDismissed(false);
      setReview((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const r of ui) {
          if (r.baseline !== null && next[r.path] === undefined) {
            next[r.path] = r.baseline;
            changed = true;
          }
        }
        return changed ? next : prev;
      });

      const key = ++flashKeyRef.current;
      setLiveEdits((prev) => {
        const m = new Map(prev.map((e) => [e.path, e]));
        for (const r of ui) {
          const old = m.get(r.path);
          m.delete(r.path);
          m.set(r.path, {
            path: r.path,
            adds: r.total ? r.total.adds : (old?.adds ?? 0) + r.adds,
            dels: r.total ? r.total.dels : (old?.dels ?? 0) + r.dels,
            at: Date.now(),
          });
        }
        return [...m.values()].slice(-100);
      });
      setPillVisible(true);
      window.clearTimeout(pillTimerRef.current);
      // The bar hides after a while, but a pending "Show latest" keeps it up until it is used,
      // the file is opened, or the bar is dismissed.
      pillTimerRef.current = window.setTimeout(() => setPillVisible(false), 10000);

      setTabPulse((prev) => ({ ...prev, ...Object.fromEntries(ui.map((r) => [r.path, key])) }));
      window.setTimeout(
        () =>
          setTabPulse((prev) => {
            const next = { ...prev };
            for (const r of ui) if (next[r.path] === key) delete next[r.path];
            return next;
          }),
        1800
      );

      // Follow target: stay on the active file when the agent edited it, else the latest file.
      const activePath = tabsRef.current.find((t) => t.id === activeTabIdRef.current)?.path;
      const target = ui.find((r) => r.path === activePath) ?? ui[ui.length - 1];
      cacheText(target.path);
      setLiveFlash({
        path: target.path,
        key,
        ranges: target.ranges,
        anchor: target.anchor,
        text: target.textLf,
      });
      window.setTimeout(() => setLiveFlash((f) => (f?.key === key ? null : f)), 2500);
      if (followRef.current) {
        const busy = editorDirtyRef.current || Date.now() - userActivityRef.current < 4000;
        if (busy) setPausedJump(target.path);
        else if (target.path !== activePath) {
          const fs = followSwitchRef.current;
          const wait = fs.at + FOLLOW_SWITCH_DWELL_MS - Date.now();
          window.clearTimeout(fs.timer);
          if (wait <= 0) {
            fs.at = Date.now();
            focusPath(target.path);
          } else {
            // Switched moments ago: switch once more when the dwell ends, to whatever is latest.
            fs.path = target.path;
            fs.timer = window.setTimeout(() => {
              const p = fs.path;
              fs.path = null;
              if (!p || !followRef.current) return;
              if (editorDirtyRef.current || Date.now() - userActivityRef.current < 4000) {
                setPausedJump(p);
                return;
              }
              fs.at = Date.now();
              focusPath(p, true);
            }, wait);
          }
        }
      }
    };

    fsChainRef.current = fsChainRef.current
      .then(run)
      .catch(() => {})
      .finally(() => files.forEach((p) => inflightRef.current.delete(p)));
  };

  useEffect(() => {
    if (pausedJump && activeTab?.path === pausedJump) setPausedJump(null);
  }, [pausedJump, activeTab]);

  const toggleFollow = () => {
    const next = !followEdits;
    setFollowEdits(next);
    setPref('vireo-follow-edits', next ? '1' : '0');
    setPausedJump(null);
  };

  const reviewPaths = Object.keys(review);

  const setReviewBaseFor = useCallback((path: string, b: string | null) => {
    setReview((prev) => {
      if (b === null) {
        if (prev[path] === undefined) return prev;
        const next = { ...prev };
        delete next[path];
        return next;
      }
      const eol = (prev[path] ?? '').includes('\r\n') ? '\r\n' : '\n';
      return { ...prev, [path]: b.replace(/\r\n?/g, '\n').replace(/\n/g, eol) };
    });
  }, []);

  // Capture the current text of files that are already dirty, so the first agent edit to one of
  // them diffs against the user's own work instead of git HEAD (see seededRef).
  useEffect(() => {
    if (!gitStatus?.is_repo) return;
    // Files that went clean no longer need a seed: free their slot for files that turn dirty later.
    const dirtyNow = new Set(gitStatus.files.map((f) => f.path.replace(/\\/g, '/')));
    for (const p of seededRef.current.keys()) if (!dirtyNow.has(p)) seededRef.current.delete(p);
    const todo = gitStatus.files
      .map((f) => f.path.replace(/\\/g, '/'))
      .filter(
        (p) =>
          !p.endsWith('/') &&
          !seededRef.current.has(p) &&
          !snapshotsRef.current.has(p) &&
          !inflightRef.current.has(p)
      )
      .slice(0, Math.max(0, SEED_SNAPSHOT_LIMIT - seededRef.current.size));
    if (!todo.length) return;
    let cancelled = false;
    const timer = window.setTimeout(async () => {
      for (const p of todo) {
        if (cancelled) return;
        if (snapshotsRef.current.has(p) || inflightRef.current.has(p)) continue;
        seededRef.current.set(p, Date.now());
        try {
          const f = await api.readFile(p);
          if (cancelled) {
            seededRef.current.delete(p); // retried by the next status update
            return;
          }
          if (f.binary || f.size > 1_500_000) continue;
          if (snapshotsRef.current.has(p) || inflightRef.current.has(p)) continue;
          seededRef.current.set(p, Date.now());
          snapshotsRef.current.set(p, f.content);
          trimToBudget(snapshotsRef.current, (t) => t.length);
        } catch {
          // deleted / unreadable: nothing to snapshot
        }
      }
    }, 1000);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [gitStatus]);

  // Committed, stashed or reverted files have no pending changes left: drop them from the
  // agent-edits bar and from the review baselines (so "Undo all" can't roll back committed work).
  useEffect(() => {
    if (!gitStatus?.is_repo) return;
    const dirty = gitStatus.files.map((f) => f.path.replace(/\\/g, '/'));
    const exact = new Set(dirty);
    const dirs = dirty.filter((d) => d.endsWith('/'));
    // Only trust "clean" when this status was requested after the file's last reported change;
    // otherwise it may simply predate the edit.
    const startedAt = gitFetchRef.current.startedAt;
    const stillChanged = (p: string) =>
      exact.has(p) || dirs.some((d) => p.startsWith(d)) || (editedAtRef.current.get(p) ?? 0) >= startedAt;
    setLiveEdits((prev) => {
      const next = prev.filter((e) => stillChanged(e.path));
      return next.length === prev.length ? prev : next;
    });
    setReview((prev) => {
      const gone = Object.keys(prev).filter((p) => !stillChanged(p));
      if (!gone.length) return prev;
      const next = { ...prev };
      for (const p of gone) delete next[p];
      return next;
    });
  }, [gitStatus]);

  const handleFileUndone = (path: string, before: string, base: string) => {
    const prevLive = liveEditsRef.current.filter((e) => e.path === path);
    showToast(`Reverted agent edits in ${path}`, false, {
      label: 'Redo',
      run: () => void redoReverted([{ path, content: before }], { [path]: base }, prevLive),
    });
  };

  const keepAll = () => {
    setReview({});
    setLiveEdits([]);
    setPillVisible(false);
    setPausedJump(null);
  };

  const liveEditsRef = useRef(liveEdits);
  liveEditsRef.current = liveEdits;

  /** Puts reverted files back exactly as they were, together with the agent-edits strip. */
  const redoReverted = async (
    saved: Array<{ path: string; content: string | null }>,
    prevReview: Record<string, string>,
    prevLive: typeof liveEdits
  ) => {
    try {
      for (const { path, content } of saved) {
        if (content === null) continue;
        markSelfWrite(path);
        await api.writeFile(path, content);
      }
      await refreshGit();
      setReview((cur) => ({ ...prevReview, ...cur }));
      setLiveEdits((cur) => [...prevLive.filter((e) => !cur.some((c) => c.path === e.path)), ...cur]);
      reloadActiveContent();
      showToast(`Re-applied agent edits in ${saved.length} file${saved.length === 1 ? '' : 's'}`);
    } catch (e: unknown) {
      showToast(e instanceof Error ? e.message : 'Failed to redo agent edits', true);
    }
  };

  const undoAll = async () => {
    const entries = Object.entries(review);
    const prevReview = review;
    const prevLive = liveEdits;
    // Keep what is on disk now so the revert can be redone without loss.
    const saved: Array<{ path: string; content: string | null }> = [];
    for (const [path] of entries) {
      try {
        const f = await api.readFile(path);
        saved.push({ path, content: f.binary ? null : f.content });
      } catch {
        saved.push({ path, content: null });
      }
    }
    try {
      for (const [path, base] of entries) {
        markSelfWrite(path);
        const st = gitStatusRef.current?.files.find((f) => f.path === path);
        if (st?.untracked && base === '') {
          await api.gitDiscard(path, true);
          snapshotsRef.current.delete(path);
        } else {
          await api.writeFile(path, base);
          snapshotsRef.current.set(path, base);
        }
      }
      setReview({});
      setLiveEdits([]);
      setPillVisible(false);
      setPausedJump(null);
      await refreshGit();
      reloadActiveContent();
      showToast(`Reverted agent edits in ${entries.length} file${entries.length === 1 ? '' : 's'}`, false, {
        label: 'Redo',
        run: () => void redoReverted(saved, prevReview, prevLive),
      });
    } catch (e: unknown) {
      showToast(e instanceof Error ? e.message : 'Failed to undo agent edits', true);
    }
  };

  const openCommitDiff = useCallback(
    (
      commit: { hash: string; short_hash: string; subject: string; author: string; date: string },
      file: CommitFileChange,
      allFiles: CommitFileChange[]
    ) => {
      const id = `commit:${commit.hash}:${file.path}`;
      const tab: OpenTab = {
        id,
        path: file.path,
        mode: 'commit-diff',
        commitHash: commit.hash,
        commitShortHash: commit.short_hash,
        commitSubject: commit.subject,
        commitAuthor: commit.author,
        commitDate: commit.date,
        oldPath: file.old_path,
        commitFiles: allFiles,
      };
      setTabs((prev) => {
        const existing = prev.find((t) => t.id === id);
        if (existing) return prev.map((t) => (t.id === id ? tab : t));
        return [...prev, tab];
      });
      setActiveTabId(id);
    },
    []
  );

  const openCompareDiff = useCallback(
    (
      commit: { hash: string; short_hash: string; subject: string },
      file: CommitFileChange,
      allFiles: CommitFileChange[]
    ) => {
      const id = `compare:${commit.hash}:${file.path}`;
      const tab: OpenTab = {
        id,
        path: file.path,
        mode: 'compare-diff',
        commitHash: commit.hash,
        commitShortHash: commit.short_hash,
        commitSubject: commit.subject,
        oldPath: file.old_path,
        commitFiles: allFiles,
      };
      setTabs((prev) => {
        const existing = prev.find((t) => t.id === id);
        if (existing) return prev.map((t) => (t.id === id ? tab : t));
        return [...prev, tab];
      });
      setActiveTabId(id);
    },
    []
  );

  const openGraphTab = useCallback((selectedHash?: string) => {
    const id = 'git-graph';
    if (selectedHash) setGraphSelectedHash(selectedHash);
    setTabs((prev) => {
      if (prev.some((t) => t.id === id)) return prev;
      return [...prev, { id, path: 'Git Graph', mode: 'graph' }];
    });
    setActiveTabId(id);
  }, []);

  const openSettingsTab = useCallback(() => {
    const id = 'settings';
    setTabs((prev) => (prev.some((t) => t.id === id) ? prev : [...prev, { id, path: 'Settings', mode: 'settings' }]));
    setActiveTabId(id);
  }, []);

  const openReleaseTab = useCallback(() => {
    const id = 'release';
    setTabs((prev) => (prev.some((t) => t.id === id) ? prev : [...prev, { id, path: 'Releases', mode: 'release' }]));
    setActiveTabId(id);
  }, []);

  const openShortcutsTab = useCallback(() => {
    const id = 'shortcuts';
    setTabs((prev) =>
      prev.some((t) => t.id === id) ? prev : [...prev, { id, path: 'Keyboard Shortcuts', mode: 'shortcuts' }]
    );
    setActiveTabId(id);
  }, []);

  const rememberClosed = (closed: OpenTab[]) => {
    const ids = new Set(closed.map((t) => t.id));
    closedTabsRef.current = [...closedTabsRef.current.filter((t) => !ids.has(t.id)), ...closed].slice(-25);
  };

  const reopenClosedTab = () => {
    const stack = closedTabsRef.current;
    while (stack.length > 0) {
      const t = stack.pop()!;
      if (tabsRef.current.some((x) => x.id === t.id)) continue;
      setTabs((prev) => (prev.some((x) => x.id === t.id) ? prev : [...prev, t]));
      setActiveTabId(t.id);
      return;
    }
  };

  const closeTab = (id: string) => {
    rememberClosed(tabsRef.current.filter((t) => t.id === id));
    contentCacheRef.current.delete(id);
    setTabs((prev) => {
      const next = prev.filter((t) => t.id !== id);
      if (activeTabId === id) {
        setActiveTabId(next.length > 0 ? next[next.length - 1].id : null);
      }
      return next;
    });
  };

  // Close every tab for which `shouldClose` is true; keep the active tab if it survives,
  // otherwise fall back to the last remaining tab.
  const closeTabsWhere = (shouldClose: (t: OpenTab, index: number) => boolean) => {
    const next = tabs.filter((t, i) => !shouldClose(t, i));
    rememberClosed(tabs.filter((t) => !next.includes(t)));
    for (const t of tabs) if (!next.includes(t)) contentCacheRef.current.delete(t.id);
    setTabs(next);
    if (!next.some((t) => t.id === activeTabId)) {
      setActiveTabId(next.length > 0 ? next[next.length - 1].id : null);
    }
  };

  const buildTabMenuItems = (tabId: string): ContextMenuItem[] => {
    const idx = tabs.findIndex((t) => t.id === tabId);
    return [
      { id: 'close', label: 'Close', icon: <X size={13} />, onClick: () => closeTab(tabId) },
      {
        id: 'close-others',
        label: 'Close Others',
        disabled: tabs.length < 2,
        onClick: () => closeTabsWhere((t) => t.id !== tabId),
      },
      {
        id: 'close-right',
        label: 'Close to the Right',
        disabled: idx < 0 || idx === tabs.length - 1,
        onClick: () => closeTabsWhere((_t, i) => i > idx),
      },
      {
        id: 'close-all',
        label: 'Close All',
        dividerBefore: true,
        danger: true,
        onClick: () => closeTabsWhere(() => true),
      },
    ];
  };

  const activeFilePath =
    activeTab && (activeTab.mode === 'code' || activeTab.mode === 'diff') ? activeTab.path : null;
  const fileTask = useMemo(() => activeFileTask(activeFilePath), [activeFilePath]);
  const rankedTasks = useMemo(
    () =>
      rankTasks([...tasks, ...taskPrefs.local], {
        prefs: taskPrefs,
        projectDefault: projectDefaultTask,
        activeFile: activeFilePath,
      }),
    [tasks, taskPrefs, projectDefaultTask, activeFilePath]
  );

  const launchTasks = (launches: TaskLaunch[], action: 'run' | 'stop' = 'run') => {
    if (launches.length === 0) return;
    if (action === 'run') setShowTerminal(true);
    setPendingCmd({ id: Date.now(), action, tasks: launches });
  };

  const handleRunTask = (task: TaskItem, opts?: { newTab?: boolean }) => {
    setShowRunMenu(false);
    const byId = new Map<string, TaskItem>(
      [...rankedTasks, ...(fileTask ? [fileTask] : [])].map((t) => [t.id, t])
    );
    const varCtx = { workspacePath: workspace.path, activeFile: activeFilePath };
    const launches: TaskLaunch[] = [];
    const seen = new Set<string>();
    // Dependencies start together with the task (compound tasks), each in its own tab.
    const collect = (t: TaskItem): boolean => {
      if (seen.has(t.id)) return true;
      seen.add(t.id);
      for (const depId of t.depends_on) {
        const dep = byId.get(depId);
        if (!dep) {
          showToast(`Task "${t.name}" depends on unknown task "${depId}"`, true);
          return false;
        }
        if (!collect(dep)) return false;
      }
      if (t.command.trim()) {
        const command = expandVars(t.command, varCtx, (v) =>
          showToast('${' + v + '} needs an open file', true)
        );
        if (command === null) return false;
        launches.push({
          taskId: t.id,
          name: t.name,
          command,
          cwd: t.cwd,
          env: t.env,
          newTab: opts?.newTab,
        });
      }
      return true;
    };
    if (!collect(task)) return;
    recordRun(task.id);
    launchTasks(launches);
  };

  const handleStopTask = (task: TaskItem) => {
    const ids = [task.id, ...task.depends_on];
    launchTasks(
      ids.map((taskId) => ({ taskId, name: task.name, command: '' })),
      'stop'
    );
  };

  const handleRunAdHoc = (command: string) => {
    const taskId = `adhoc:${command}`;
    launchTasks([
      { taskId, name: command.length > 24 ? `${command.slice(0, 24)}…` : command, command },
    ]);
  };

  const handleSaveTask = async (draft: TaskDraft) => {
    const cwd = draft.cwd.trim();
    if (draft.scope === 'personal') {
      const id = draft.id?.startsWith('local:') ? draft.id : `local:${slugify(draft.name)}`;
      saveLocal({
        id,
        name: draft.name.trim(),
        command: draft.command.trim(),
        source: 'personal',
        cwd,
        category: draft.category,
        score: 150,
        custom: false,
        local: true,
        env: {},
        depends_on: [],
      });
      return;
    }
    const existing = draft.id?.startsWith('custom:')
      ? tasks.find((t) => t.id === draft.id)
      : undefined;
    await api.saveCustomTask({
      id: existing?.id,
      name: draft.name.trim(),
      command: draft.command.trim(),
      cwd,
      category: draft.category,
      env: existing?.env,
    });
    refreshTasks();
  };

  const handleDeleteTask = async (task: TaskItem) => {
    if (task.local) {
      removeLocal(task.id);
      return;
    }
    try {
      await api.deleteCustomTask(task.id);
      refreshTasks();
    } catch (e) {
      showToast(e instanceof Error ? e.message : 'Failed to delete task', true);
    }
  };

  const handleAskAgent = useCallback((text: string) => {
    setShowAgent(true);
    setAgentDraftAppend({ id: Date.now(), text });
  }, []);
  const handleToggleTerminalMaximize = useCallback(() => setTerminalMaximized((v) => !v), []);
  const handleCloseTerminal = useCallback(() => setShowTerminal(false), []);

  const handleSwitchWorkspace = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!wsDraft.trim()) return;
    try {
      const info = await api.setWorkspace(wsDraft.trim());
      setWorkspace(info);
      setEditingWs(false);
      setTabs([]);
      closedTabsRef.current = [];
      setActiveTabId(null);
      await loadWorkspaceData();
      showToast(`Opened workspace: ${info.name}`);
    } catch (err: unknown) {
      showToast(err instanceof Error ? err.message : 'Failed to open path', true);
    }
  };

  const handlePickWorkspace = async () => {
    try {
      const info = await api.pickWorkspace();
      if (!info) return;
      setWorkspace(info);
      setWsDraft(info.path);
      setEditingWs(false);
      setTabs([]);
      closedTabsRef.current = [];
      setActiveTabId(null);
      await loadWorkspaceData();
      showToast(`Opened workspace: ${info.name}`);
    } catch (err: unknown) {
      showToast(err instanceof Error ? err.message : 'Failed to open folder', true);
    }
  };

  const handleNewWindow = async () => {
    try {
      await api.newWindow();
      showToast('Opening a new window…');
    } catch (err: unknown) {
      showToast(err instanceof Error ? err.message : 'Failed to open a new window', true);
    }
  };

  const handleImportVsCodeTheme = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    if (!file) return;
    try {
      const text = await file.text();
      const parsed = parseVsCodeThemeJson(text, file.name.replace(/\.json$/i, ''));
      const next = [...themes.filter((t) => t.id !== parsed.id), parsed];
      const customOnly = next.filter(
        (t) => !BUILTIN_THEMES.some((b) => b.id === t.id)
      );
      setThemes(next);
      setThemeId(parsed.id);
      setPrefs({
        'vireo-custom-themes': JSON.stringify(customOnly),
        'vireo-theme': parsed.id,
        'vireo-theme-meta': themeMetaJson(parsed),
      });
      setShowThemeMenu(false);
      showToast(`Imported theme: ${parsed.name}`);
    } catch {
      showToast('Invalid VS Code theme JSON file', true);
    }
    e.target.value = '';
  };

  // Measure the workbench itself (not the window): correct under CSS zoom, devtools docking, etc.
  useEffect(() => {
    const el = workbenchRef.current;
    if (!el) return;
    const ro = new ResizeObserver((entries) => {
      const r = entries[0].contentRect;
      setWorkbenchSize((prev) =>
        Math.round(prev.w) === Math.round(r.width) && Math.round(prev.h) === Math.round(r.height)
          ? prev
          : { w: r.width, h: r.height }
      );
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // Persist preferred sizes
  const lastSavedLayoutRef = useRef({ sidebarWidth, agentWidth, terminalHeight });
  useEffect(() => {
    const prev = lastSavedLayoutRef.current;
    if (
      prev.sidebarWidth !== sidebarWidth ||
      prev.agentWidth !== agentWidth ||
      prev.terminalHeight !== terminalHeight
    ) {
      lastSavedLayoutRef.current = { sidebarWidth, agentWidth, terminalHeight };
      saveLayout({ sidebarWidth, agentWidth, terminalHeight });
    }
  }, [sidebarWidth, agentWidth, terminalHeight]);

  // The panel the user most recently opened wins when both side panels cannot fit.
  const prevShown = useRef({ sidebar: showSidebar, agent: showAgent });
  useEffect(() => {
    const prev = prevShown.current;
    if (showSidebar && !prev.sidebar) setPanelPriority('sidebar');
    else if (showAgent && !prev.agent) setPanelPriority('agent');
    prevShown.current = { sidebar: showSidebar, agent: showAgent };
  }, [showSidebar, showAgent]);

  const widths = solveWidths({
    total: workbenchSize.w,
    wantSidebar: showSidebar,
    wantAgent: showAgent,
    sidebar: sidebarWidth,
    agent: agentWidth,
    priority: panelPriority,
  });
  const termLayout = solveTerminalHeight({
    totalHeight: workbenchSize.h,
    hasTabBar: tabs.length > 0,
    preferred: terminalHeight,
  });
  // Maximized dock: tall enough for full-screen TUIs while keeping the editor/diff visible.
  const termHeight = terminalMaximized
    ? Math.max(termLayout.height, Math.min(termLayout.max, Math.round(workbenchSize.h * 0.75)))
    : termLayout.height;

  // Once shown, the terminal and agent panels stay mounted (hidden via CSS) so hiding
  // them never kills running shells or CLI agent sessions.
  const terminalMountedRef = useRef(false);
  if (showTerminal) terminalMountedRef.current = true;
  const agentMountedRef = useRef(false);
  if (widths.agentVisible) agentMountedRef.current = true;

  const toggleSidebar = () => {
    if (showSidebar && !widths.sidebarVisible) setPanelPriority('sidebar');
    else setShowSidebar((v) => !v);
  };
  const toggleAgent = () => {
    if (showAgent && !widths.agentVisible) setPanelPriority('agent');
    else setShowAgent((v) => !v);
  };

  const cycleTab = (dir: 1 | -1) => {
    const list = tabsRef.current;
    if (list.length < 2) return;
    const i = list.findIndex((t) => t.id === activeTabIdRef.current);
    setActiveTabId(list[(i + dir + list.length) % list.length].id);
  };
  const openTerminalAt = (cwd: string) => {
    setNewShellCwd(cwd);
    setShowTerminal(true);
    setNewShellSignal((n) => n + 1);
  };
  const showSidebarView = (tab: SidebarTab) => {
    setShowSidebar(true);
    setSidebarTab(tab);
  };

  // Re-assigned every render so the global key handler always sees fresh closures.
  actionsRef.current = {
    quickOpen: () => setQuickOpenVisible((v) => !v),
    openFolder: () => void handlePickWorkspace(),
    newWindow: () => void handleNewWindow(),
    newTerminal: () => {
      setNewShellCwd('');
      setShowTerminal(true);
      setNewShellSignal((n) => n + 1);
    },
    reopenTab: reopenClosedTab,
    openSettings: openSettingsTab,
    openShortcuts: openShortcutsTab,
    saveFile: () => window.dispatchEvent(new CustomEvent('vireo:save-file')),
    toggleSidebar,
    toggleTerminal: () => setShowTerminal((v) => !v),
    toggleAgent,
    showExplorer: () => showSidebarView('explorer'),
    showSearch: () => showSidebarView('search'),
    showSourceControl: () => showSidebarView('changes'),
    openGitGraph: () => openGraphTab(),
    openReleases: openReleaseTab,
    closeTab: () => {
      const id = activeTabIdRef.current;
      if (id) closeTab(id);
    },
    closeAllTabs: () => closeTabsWhere(() => true),
    nextTab: () => cycleTab(1),
    prevTab: () => cycleTab(-1),
    zoomIn: () => adjustZoom((z) => z + ZOOM_STEP),
    zoomOut: () => adjustZoom((z) => z - ZOOM_STEP),
    zoomReset: () => adjustZoom(1.0),
  };

  const activeFileStatus =
    activeTab && (activeTab.mode === 'diff' || activeTab.mode === 'code')
      ? gitStatus?.files.find((f) => f.path === activeTab.path)
      : undefined;

  const activeCommitContext =
    activeTab &&
    (activeTab.mode === 'commit-diff' || activeTab.mode === 'compare-diff') &&
    activeTab.commitHash
      ? {
          mode: activeTab.mode === 'commit-diff' ? ('commit' as const) : ('compare' as const),
          hash: activeTab.commitHash,
          shortHash: activeTab.commitShortHash || activeTab.commitHash.slice(0, 7),
          subject: activeTab.commitSubject || '',
          author: activeTab.commitAuthor,
          date: activeTab.commitDate,
        }
      : null;

  const activeFileNav = (() => {
    if (!activeTab) return null;
    if (activeTab.mode === 'diff' && gitStatus && gitStatus.files.length > 1) {
      const idx = gitStatus.files.findIndex((f) => f.path === activeTab.path);
      if (idx === -1) return null;
      const go = (delta: number) => {
        const nextIdx = (idx + delta + gitStatus.files.length) % gitStatus.files.length;
        const f = gitStatus.files[nextIdx];
        openDiff(f.path, f.staged && !f.unstaged);
      };
      return {
        index: idx,
        total: gitStatus.files.length,
        onPrev: () => go(-1),
        onNext: () => go(1),
      };
    }
    if (
      (activeTab.mode === 'commit-diff' || activeTab.mode === 'compare-diff') &&
      activeTab.commitFiles &&
      activeTab.commitFiles.length > 1 &&
      activeTab.commitHash
    ) {
      const files = activeTab.commitFiles;
      const idx = files.findIndex((f) => f.path === activeTab.path);
      if (idx === -1) return null;
      const go = (delta: number) => {
        const nextIdx = (idx + delta + files.length) % files.length;
        const nextFile = files[nextIdx];
        if (activeTab.mode === 'commit-diff') {
          openCommitDiff(
            {
              hash: activeTab.commitHash!,
              short_hash: activeTab.commitShortHash || activeTab.commitHash!.slice(0, 7),
              subject: activeTab.commitSubject || '',
              author: activeTab.commitAuthor || '',
              date: activeTab.commitDate || '',
            },
            nextFile,
            files
          );
        } else {
          openCompareDiff(
            {
              hash: activeTab.commitHash!,
              short_hash: activeTab.commitShortHash || activeTab.commitHash!.slice(0, 7),
              subject: activeTab.commitSubject || '',
            },
            nextFile,
            files
          );
        }
      };
      return {
        index: idx,
        total: files.length,
        onPrev: () => go(-1),
        onNext: () => go(1),
      };
    }
    return null;
  })();

  return (
    <AgentSettingsProvider onToast={showToast}>
    <div className="h-screen w-screen flex flex-col overflow-hidden bg-[var(--bg-base)] text-[var(--text-primary)]">
      {/* Title Bar (custom, frameless window) */}
      <header
        onMouseDown={handleTitleBarMouseDown}
        className="h-[38px] grid grid-cols-[1fr_auto_1fr] items-center gap-3 border-b border-[var(--divider)] bg-[var(--bg-activity)] shrink-0 select-none"
      >
        {/* Left: brand and workspace */}
        <div className={`flex items-center gap-1 min-w-0 ${nativeWindow?.mac && !nativeWindow.fullscreen ? 'pl-[84px]' : 'pl-3'}`}>
          <VireoLogo size={18} className="shrink-0 mr-1.5" />

          {editingWs ? (
            <form onSubmit={handleSwitchWorkspace} className="flex items-center min-w-0">
              <input
                value={wsDraft}
                onChange={(e) => setWsDraft(e.target.value)}
                onBlur={() => setEditingWs(false)}
                autoFocus
                className="w-72 h-7 px-2 text-[12.5px] font-mono rounded-md bg-[var(--bg-input)] border border-[var(--accent)] text-[var(--text-primary)] outline-none"
                placeholder="C:\path\to\repo"
              />
            </form>
          ) : (
            <>
              <button
                onClick={() => {
                  setWsDraft(workspace.path);
                  setEditingWs(true);
                }}
                className="flex items-center gap-1.5 h-7 px-2 rounded-md hover:bg-[var(--bg-hover)] text-[13px] font-medium text-[var(--text-primary)] max-w-[240px] cursor-pointer transition-colors"
                title={`${workspace.path}\nClick to edit the path`}
              >
                <FolderGit2 size={14} className="text-[var(--text-muted)] shrink-0" />
                <span className="truncate">{workspace.name}</span>
              </button>
              <button
                onClick={handlePickWorkspace}
                className="w-7 h-7 flex items-center justify-center rounded-md text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] shrink-0 cursor-pointer transition-colors"
                title="Open Folder"
                aria-label="Open Folder"
              >
                <FolderOpen size={15} />
              </button>
              {nativeWindow && (
                <button
                  onClick={handleNewWindow}
                  className="w-7 h-7 flex items-center justify-center rounded-md text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] shrink-0 cursor-pointer transition-colors"
                  title={withShortcut('New Window', 'newWindow')}
                  aria-label="New Window"
                >
                  <AppWindow size={15} />
                </button>
              )}
            </>
          )}
        </div>

        {/* Center: Quick Open */}
        <button
          onClick={() => setQuickOpenVisible(true)}
          className="hidden md:flex items-center gap-2 h-[26px] px-2.5 w-[300px] lg:w-[380px] rounded-md border border-[var(--border)] bg-[var(--bg-input)] hover:border-[var(--text-dim)] text-[12.5px] text-[var(--text-dim)] cursor-pointer transition-colors"
        >
          <Search size={13} className="shrink-0" />
          <span className="flex-1 text-left truncate">Search files, themes, and tasks</span>
          <kbd className="text-[10.5px] font-mono text-[var(--text-dim)]">{shortcutLabel('quickOpen')}</kbd>
        </button>

        {/* Right: actions, layout toggles, window controls */}
        <div className="flex items-center justify-end h-full min-w-0">
          <div className="flex items-center gap-1 pr-2">
            {/* Run Scripts */}
            <RunMenu
              open={showRunMenu}
              onOpenChange={(v) => {
                setShowRunMenu(v);
                if (v) {
                  setShowThemeMenu(false);
                  refreshTasks();
                }
              }}
              tasks={rankedTasks}
              prefs={taskPrefs}
              fileTask={fileTask}
              runningIds={liveTaskIds}
              onRun={handleRunTask}
              onRunAdHoc={handleRunAdHoc}
              onStop={handleStopTask}
              onTogglePin={(t) => setPinned(taskPrefs.pinned === t.id ? null : t.id)}
              onSave={handleSaveTask}
              onDelete={handleDeleteTask}
            />

            {/* Theme Picker */}
            <div className="relative" data-no-drag>
              <button
                onClick={() => {
                  setShowThemeMenu((v) => !v);
                  setShowRunMenu(false);
                }}
                data-theme-toggle
                className={`w-7 h-7 flex items-center justify-center rounded-md cursor-pointer transition-colors ${
                  showThemeMenu
                    ? 'bg-[var(--bg-active)] text-[var(--text-primary)]'
                    : 'text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]'
                }`}
                title={`Theme: ${activeTheme.name}`}
                aria-label="Change theme"
              >
                <Palette size={15} />
              </button>
              {showThemeMenu && (
                <div
                  data-theme-menu
                  className="absolute right-0 top-full mt-1.5 w-60 rounded-lg border border-[var(--border)] bg-[var(--bg-elevated)] shadow-xl z-40 flex flex-col max-h-[min(75vh,640px)]"
                >
                  <div className="overflow-y-auto py-1">
                    {themeGroups.map((group) => (
                      <div key={group.label}>
                        <div className="px-3 pt-2 pb-1 text-[10.5px] uppercase font-semibold tracking-wider text-[var(--text-dim)]">
                          {group.label}
                        </div>
                        {group.items.map((th) => {
                          const active = th.id === activeTheme.id;
                          return (
                            <button
                              key={th.id}
                              onClick={() => {
                                selectTheme(th);
                                setShowThemeMenu(false);
                              }}
                              className={`w-full text-left px-3 h-7 text-[12.5px] flex items-center justify-between gap-3 cursor-pointer ${
                                active
                                  ? 'bg-[var(--accent)] text-[var(--accent-fg)]'
                                  : 'hover:bg-[var(--bg-hover)] text-[var(--text-primary)]'
                              }`}
                            >
                              <span className="truncate">{th.name}</span>
                              <span
                                className="shrink-0 flex h-3.5 w-9 overflow-hidden rounded-full border border-white/20"
                                aria-hidden
                              >
                                <span className="flex-1" style={{ background: th.vars['--bg-base'] }} />
                                <span className="flex-1" style={{ background: th.syntax.keyword }} />
                                <span className="flex-1" style={{ background: th.syntax.string }} />
                                <span className="flex-1" style={{ background: th.vars['--accent'] }} />
                              </span>
                            </button>
                          );
                        })}
                      </div>
                    ))}
                  </div>
                  <div className="shrink-0 border-t border-[var(--border)] py-1.5 px-2">
                    <button
                      onClick={() => themeFileInputRef.current?.click()}
                      className="w-full py-1.5 px-2 text-[12.5px] text-left whitespace-nowrap rounded hover:bg-[var(--bg-hover)] text-[var(--accent)] flex items-center gap-1.5 cursor-pointer"
                      title="Import a VS Code color theme (.json)"
                    >
                      <Upload size={13} />
                      <span className="truncate">Import VS Code theme…</span>
                    </button>
                    <input
                      ref={themeFileInputRef}
                      type="file"
                      accept=".json"
                      onChange={handleImportVsCodeTheme}
                      className="hidden"
                    />
                  </div>
                </div>
              )}
            </div>

            <div className="h-4 w-px bg-[var(--border)] mx-1" />

            {/* Layout Toggles */}
            {(
              [
                { on: widths.sidebarVisible, toggle: toggleSidebar, Icon: PanelLeft, label: withShortcut('Toggle Sidebar', 'toggleSidebar') },
                { on: showTerminal, toggle: () => setShowTerminal((v) => !v), Icon: PanelBottom, label: withShortcut('Toggle Terminal', 'toggleTerminal') },
                { on: widths.agentVisible, toggle: toggleAgent, Icon: PanelRight, label: withShortcut('Toggle Agent Panel', 'toggleAgent') },
              ] as const
            ).map(({ on, toggle, Icon, label }) => (
              <button
                key={label}
                onClick={toggle}
                className={`w-7 h-7 flex items-center justify-center rounded-md cursor-pointer transition-colors ${
                  on
                    ? 'text-[var(--text-primary)] hover:bg-[var(--bg-hover)]'
                    : 'text-[var(--text-dim)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-muted)]'
                }`}
                title={label}
                aria-label={label}
                aria-pressed={on}
              >
                <Icon size={15} />
              </button>
            ))}
          </div>

          {/* Window Controls (macOS uses its native traffic lights instead) */}
          {nativeWindow && !nativeWindow.mac && (
            <div className="flex h-full shrink-0">
              <button
                onClick={() => windowAction('minimize')}
                className="w-[46px] h-full flex items-center justify-center text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors"
                title="Minimize"
                aria-label="Minimize"
              >
                <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
                  <path d="M0 5.5h10" stroke="currentColor" strokeWidth="1" />
                </svg>
              </button>
              <button
                onClick={() => windowAction('toggle_maximize')}
                className="w-[46px] h-full flex items-center justify-center text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors"
                title={nativeWindow.maximized ? 'Restore' : 'Maximize'}
                aria-label={nativeWindow.maximized ? 'Restore' : 'Maximize'}
              >
                {nativeWindow.maximized ? (
                  <svg width="10" height="10" viewBox="0 0 10 10" fill="none" aria-hidden="true">
                    <path d="M2.5 2.5V0.5h7v7h-2" stroke="currentColor" strokeWidth="1" />
                    <rect x="0.5" y="2.5" width="7" height="7" stroke="currentColor" strokeWidth="1" />
                  </svg>
                ) : (
                  <svg width="10" height="10" viewBox="0 0 10 10" fill="none" aria-hidden="true">
                    <rect x="0.5" y="0.5" width="9" height="9" stroke="currentColor" strokeWidth="1" />
                  </svg>
                )}
              </button>
              <button
                onClick={() => windowAction('close')}
                className="w-[46px] h-full flex items-center justify-center text-[var(--text-muted)] hover:bg-[#e81123] hover:text-white transition-colors"
                title="Close"
                aria-label="Close"
              >
                <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
                  <path d="M0.5 0.5l9 9M9.5 0.5l-9 9" stroke="currentColor" strokeWidth="1" />
                </svg>
              </button>
            </div>
          )}
        </div>
      </header>

      <AskpassDialog prompt={askpassQueue[0] ?? null} onSubmit={answerAskpass} />

      {/* Main Workbench Area */}
      <div ref={workbenchRef} className="flex-1 flex min-h-0 min-w-0 overflow-hidden">
        {/* Left Sidebar */}
        {widths.sidebarVisible && (
          <>
            <div style={{ width: widths.sidebarWidth }} className="shrink-0 h-full overflow-hidden">
              <Sidebar
                activeTab={sidebarTab}
                onTabChange={(t) => {
                  if (t === sidebarTab) setShowSidebar(false);
                  else setSidebarTab(t);
                }}
                gitStatus={gitStatus}
                selectedPath={
                  activeTab?.mode === 'diff' || activeTab?.mode === 'code' || activeTab?.mode === 'merge'
                    ? activeTab.path
                    : null
                }
                selectedTabId={activeTabId}
                workspacePath={workspace.path}
                onOpenDiff={openDiff}
                onOpenFile={openFile}
                onOpenCommitDiff={openCommitDiff}
                onOpenCompareDiff={openCompareDiff}
                onOpenGraphTab={openGraphTab}
                onRefreshGit={refreshGit}
                onToast={showToast}
                fsVersion={fsVersion}
                recentPaths={tabPulse}
                onAskAgent={handleAskAgent}
                onOpenTerminal={openTerminalAt}
                onOpenShortcuts={openShortcutsTab}
                onOpenRelease={openReleaseTab}
                releaseActive={activeTab?.mode === 'release'}
              />
            </div>
            <ResizeHandle
              orientation="vertical"
              direction={1}
              label="Resize sidebar"
              value={widths.sidebarWidth}
              min={SIDEBAR.min}
              max={widths.sidebarMax}
              onChange={setSidebarWidth}
              onReset={() => setSidebarWidth(SIDEBAR.def)}
            />
          </>
        )}

        {/* Collapsed sidebar: keep the icon rail so the panel can be reopened from it */}
        {!widths.sidebarVisible && (
          <div className="shrink-0 h-full overflow-hidden">
            <Sidebar
              railOnly
              activeTab={sidebarTab}
              onTabChange={(t) => {
                setSidebarTab(t);
                if (showSidebar) setPanelPriority('sidebar');
                else setShowSidebar(true);
              }}
              gitStatus={gitStatus}
              selectedPath={null}
              selectedTabId={null}
              workspacePath={workspace.path}
              onOpenDiff={openDiff}
              onOpenFile={openFile}
              onOpenCommitDiff={openCommitDiff}
              onOpenCompareDiff={openCompareDiff}
              onOpenGraphTab={openGraphTab}
              onRefreshGit={refreshGit}
              onToast={showToast}
              fsVersion={fsVersion}
              onAskAgent={handleAskAgent}
              onOpenShortcuts={openShortcutsTab}
                onOpenRelease={openReleaseTab}
                releaseActive={activeTab?.mode === 'release'}
            />
          </div>
        )}

        {/* Center Column: Diff/Code/Graph + Bottom Terminal */}
        <div className="flex-1 flex flex-col min-w-0 min-h-0">
          {/* Open Tabs Bar */}
          {tabs.length > 0 && (
            <div className="relative h-10 shrink-0 bg-[var(--bg-sidebar)]">
              {/* One unbroken hairline under the bar; the active tab's underline paints over it. */}
              <div className="pointer-events-none absolute inset-x-0 bottom-0 h-px bg-[var(--divider)]" />
            <div
              className="relative flex items-stretch gap-0.5 h-full px-1 overflow-x-auto overflow-y-hidden [scrollbar-width:none]"
              onWheel={(e) => {
                // No visible scrollbar: map a plain mouse wheel to horizontal scrolling.
                if (Math.abs(e.deltaY) > Math.abs(e.deltaX)) e.currentTarget.scrollLeft += e.deltaY;
              }}
              onWheelCapture={() => (userActivityRef.current = Date.now())}
              onPointerDownCapture={() => (userActivityRef.current = Date.now())}
            >
              {tabs.map((tab) => {
                const active = tab.id === activeTabId;
                const baseName = tab.path.split('/').pop() || tab.path;
                const label =
                  tab.mode === 'graph'
                    ? 'Git Graph'
                    : tab.mode === 'settings'
                    ? 'Settings'
                    : tab.mode === 'shortcuts'
                    ? 'Keyboard Shortcuts'
                    : tab.mode === 'release'
                    ? 'Releases'
                    : tab.mode === 'commit-diff'
                    ? `${baseName} (${tab.commitShortHash})`
                    : tab.mode === 'compare-diff'
                    ? `${baseName} (${tab.commitShortHash}↔WT)`
                    : tab.mode === 'merge'
                    ? `${baseName} (Merge)`
                    : baseName;
                return (
                  <div
                    key={tab.id}
                    onClick={() => setActiveTabId(tab.id)}
                    onAuxClick={(e) => {
                      if (e.button === 1) {
                        e.preventDefault();
                        closeTab(tab.id);
                      }
                    }}
                    onContextMenu={(e) => {
                      e.preventDefault();
                      setTabMenu({ x: e.clientX, y: e.clientY, tabId: tab.id });
                    }}
                    className={`group relative flex items-center gap-2 pl-3 pr-2 h-full text-[13px] cursor-pointer select-none shrink-0 transition-colors ${
                      tabPulse[tab.path] !== undefined
                        ? `tab-pulse-${tabPulse[tab.path] % 2}`
                        : ''
                    } ${
                      active
                        ? 'text-[var(--text-primary)]'
                        : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
                    }`}
                  >
                    {active && (
                      <span className="pointer-events-none absolute inset-x-2 bottom-0 z-[1] h-0.5 rounded-full bg-[var(--accent)]" />
                    )}
                    {tab.mode === 'graph' ? (
                      <GitFork size={14} className="text-[var(--accent)] shrink-0" />
                    ) : tab.mode === 'settings' ? (
                      <Settings size={14} className="text-[var(--accent)] shrink-0" />
                    ) : tab.mode === 'shortcuts' ? (
                      <Keyboard size={14} className="text-[var(--accent)] shrink-0" />
                    ) : tab.mode === 'release' ? (
                      <Rocket size={14} className="text-[var(--accent)] shrink-0" />
                    ) : tab.mode === 'commit-diff' ? (
                      <GitCommitHorizontal size={14} className="text-[var(--accent)] shrink-0" />
                    ) : tab.mode === 'merge' ? (
                      <GitMerge size={14} className="text-amber-400 shrink-0" />
                    ) : tab.mode === 'diff' || tab.mode === 'compare-diff' ? (
                      <GitCompare size={14} className="text-[var(--modified-fg)] shrink-0" />
                    ) : (
                      <FileIcon path={tab.path} size={14} />
                    )}
                    <span>{label}</span>
                    {(tab.mode === 'diff' || tab.mode === 'code') &&
                      (() => {
                        const edit = liveEdits.find((e) => e.path === tab.path);
                        return edit ? (
                          <span
                            className="font-mono text-[10px] tabular-nums"
                            title="Changed by an agent this session"
                          >
                            <span className="text-[var(--added-fg)]">+{edit.adds}</span>{' '}
                            <span className="text-[var(--removed-fg)]">-{edit.dels}</span>
                          </span>
                        ) : null;
                      })()}
                    <button
                      onClick={(e) => {
                        e.stopPropagation();
                        closeTab(tab.id);
                      }}
                      className={`ml-0.5 p-0.5 rounded text-[var(--text-dim)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)] cursor-pointer transition-opacity ${
                        active ? 'opacity-100' : 'opacity-0 group-hover:opacity-100 focus-visible:opacity-100'
                      }`}
                      title="Close tab"
                    >
                      <X size={13} />
                    </button>
                  </div>
                );
              })}
            </div>
            </div>
          )}
          {tabMenu && (
            <FloatingContextMenu
              x={tabMenu.x}
              y={tabMenu.y}
              items={buildTabMenuItems(tabMenu.tabId)}
              onClose={() => setTabMenu(null)}
            />
          )}

          {/* Main Viewer Stage */}
          <div
            className="flex-1 flex flex-col min-h-0 relative"
            onWheelCapture={() => (userActivityRef.current = Date.now())}
            onKeyDownCapture={() => (userActivityRef.current = Date.now())}
            onPointerDownCapture={() => (userActivityRef.current = Date.now())}
          >
            {/* Releases stays mounted while its tab is open so choices and results survive tab switches. */}
            {tabs.some((t) => t.mode === 'release') && (
              <div className={activeTab?.mode === 'release' ? 'flex-1 flex flex-col min-h-0' : 'hidden'}>
                <Suspense
                  fallback={
                    <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">
                      Loading Releases...
                    </div>
                  }
                >
                  <ReleasePage
                    active={activeTab?.mode === 'release'}
                    fsVersion={fsVersion}
                    refsFingerprint={gitStatus?.refs_fingerprint}
                    theme={activeTheme}
                    onOpenFile={(p) => openFile(p)}
                    onAskAgent={handleAskAgent}
                    onShowChanges={() => showSidebarView('changes')}
                    onRefreshGit={refreshGit}
                    onToast={showToast}
                  />
                </Suspense>
              </div>
            )}
            {!activeTab ? (
              <WelcomeScreen
                actions={[
                  { label: withShortcut('Quick Open', 'quickOpen'), onClick: () => setQuickOpenVisible(true), primary: true },
                  ...(gitStatus?.is_repo ? [{ label: 'Git Graph', onClick: () => openGraphTab() }] : []),
                  { label: 'Open Folder', onClick: handlePickWorkspace },
                  ...(nativeWindow ? [{ label: withShortcut('New Window', 'newWindow'), onClick: handleNewWindow }] : []),
                  { label: withShortcut('Terminal', 'toggleTerminal'), onClick: () => setShowTerminal(true) },
                ]}
              />
            ) : activeTab.mode === 'release' ? null : activeTab.mode === 'settings' ? (
              <Suspense
                fallback={
                  <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">
                    Loading Settings...
                  </div>
                }
              >
                <SettingsPage />
              </Suspense>
            ) : activeTab.mode === 'shortcuts' ? (
              <Suspense
                fallback={
                  <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">
                    Loading Shortcuts...
                  </div>
                }
              >
                <ShortcutsPage />
              </Suspense>
            ) : activeTab.mode === 'merge' ? (
              <Suspense
                fallback={
                  <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">
                    Loading merge editor...
                  </div>
                }
              >
                <MergeEditor
                  key={activeTab.path}
                  path={activeTab.path}
                  fsVersion={fsVersion}
                  conflictedPaths={(gitStatus?.files ?? []).filter((f) => f.conflicted).map((f) => f.path)}
                  onOpenMerge={(p) => openDiff(p)}
                  onOpenFile={(p) => openFile(p)}
                  onRefreshGit={refreshGit}
                  onToast={showToast}
                  onDone={(p) => closeTab(p)}
                  markSelfWrite={markSelfWrite}
                />
              </Suspense>
            ) : activeTab.mode === 'graph' ? (
              <Suspense
                fallback={
                  <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">
                    Loading Git Graph...
                  </div>
                }
              >
                <CommitGraphView
                  gitStatus={gitStatus}
                  workspacePath={workspace.path}
                  initialSelectedHash={graphSelectedHash}
                  onOpenCommitDiff={openCommitDiff}
                  onOpenCompareDiff={openCompareDiff}
                  onOpenDiff={openDiff}
                  onRefreshGit={refreshGit}
                  onToast={showToast}
                />
              </Suspense>
            ) : activeTab.mode === 'diff' ||
              activeTab.mode === 'commit-diff' ||
              activeTab.mode === 'compare-diff' ? (
              <Suspense
                fallback={
                  <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">
                    Loading diff viewer...
                  </div>
                }
              >
                <DiffViewer
                  diff={diffData}
                  fileStatus={activeFileStatus}
                  commitContext={activeCommitContext}
                  fileNav={activeFileNav}
                  theme={activeTheme}
                  loading={diffLoading}
                  onStage={async () => {
                    await api.gitStage({ paths: [activeTab.path] });
                    await refreshGit();
                    reloadActiveContent();
                  }}
                  onUnstage={async () => {
                    await api.gitUnstage({ paths: [activeTab.path] });
                    await refreshGit();
                    reloadActiveContent();
                  }}
                  onDiscard={async () => {
                    markSelfWrite(activeTab.path);
                    await api.gitDiscard(activeTab.path, !!activeFileStatus?.untracked);
                    await refreshGit();
                    reloadActiveContent();
                    showToast(`Discarded changes in ${activeTab.path}`);
                  }}
                  onApplyHunk={async (patch, action) => {
                    try {
                      const cached = action === 'stage' || action === 'unstage';
                      const reverse = action === 'unstage' || action === 'revert';
                      if (action === 'revert') markSelfWrite(activeTab.path);
                      const res = await api.gitApplyPatch(patch, cached, reverse);
                      if (!res.ok) {
                        throw new Error(res.stderr || `Failed to ${action} hunk`);
                      }
                      await refreshGit();
                      await reloadActiveContent();
                      showToast(
                        action === 'stage'
                          ? 'Staged hunk'
                          : action === 'unstage'
                          ? 'Unstaged hunk'
                          : 'Reverted hunk'
                      );
                    } catch (e: unknown) {
                      showToast(e instanceof Error ? e.message : `Failed to ${action} hunk`, true);
                    }
                  }}
                  onSwitchToCode={() => openFile(activeTab.path)}
                  onAskAgent={handleAskAgent}
                  onToast={showToast}
                  liveFlash={
                    liveFlash &&
                    activeTab.mode === 'diff' &&
                    !activeTab.staged &&
                    diffData?.path === liveFlash.path
                      ? {
                          key: liveFlash.key,
                          ranges: liveFlash.ranges,
                          anchor: liveFlash.anchor,
                          reveal: liveFlash.reveal,
                        }
                      : null
                  }
                  followEdits={followEdits}
                  userActivityRef={userActivityRef}
                />
              </Suspense>
            ) : mediaKind(activeTab.path) || (fileData?.path === activeTab.path && fileData.binary) ? (
              <Suspense fallback={null}>
                <FileViewer
                  key={activeTab.path}
                  path={activeTab.path}
                  kind={mediaKind(activeTab.path)}
                  meta={fileData && fileData.path === activeTab.path ? fileData : null}
                  onToast={showToast}
                />
              </Suspense>
            ) : (
              <Suspense
                fallback={
                  <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-dim)]">
                    Loading editor...
                  </div>
                }
              >
                <CodeEditor
                  workspacePath={workspace.path}
                  path={activeTab.path}
                  content={fileData && fileData.path === activeTab.path ? fileData.content : ''}
                  binary={fileData && fileData.path === activeTab.path ? fileData.binary : false}
                  followEdits={followEdits}
                  userActivityRef={userActivityRef}
                  onDirtyChange={(d) => {
                    editorDirtyRef.current = d;
                  }}
                  reviewBase={review[activeTab.path] ?? null}
                  onReviewBaseChange={(b) => setReviewBaseFor(activeTab.path, b)}
                  onFileUndone={(before, base) => handleFileUndone(activeTab.path, before, base)}
                  loading={!(fileData && fileData.path === activeTab.path)}
                  scrollTarget={
                    liveFlash && liveFlash.path === activeTab.path
                      ? {
                          key: liveFlash.key,
                          line: liveFlash.ranges.length ? liveFlash.ranges[0].from : liveFlash.anchor,
                          ranges: liveFlash.ranges,
                          reveal: liveFlash.reveal,
                          text: liveFlash.text,
                        }
                      : null
                  }
                  theme={activeTheme}
                  hasDiff={!!activeFileStatus}
                  jumpToLine={activeTab.line}
                  jumpToColumn={activeTab.col}
                  jumpToEndColumn={activeTab.colEnd}
                  jumpKey={activeTab.jumpKey}
                  onSave={async (newContent) => {
                    markSelfWrite(activeTab.path);
                    await api.writeFile(activeTab.path, newContent);
                    snapshotsRef.current.set(activeTab.path, newContent);
                    setFileData({ path: activeTab.path, content: newContent, binary: false });
                    await refreshGit();
                    showToast(`Saved ${activeTab.path}`);
                  }}
                  onSwitchToDiff={() => openDiff(activeTab.path)}
                  onAskAgent={handleAskAgent}
                />
              </Suspense>
            )}

          </div>

          {!pillDismissed &&
            (pillVisible || pausedJump || reviewPaths.length > 0) &&
            liveEdits.length > 0 && (
              /* Floating agent-edits pill: zero-height anchor sits on the viewer's bottom edge, so the pill
                 hovers just above the terminal and fits its content (shrinking to the window width). */
              <div className="relative h-0 shrink-0 z-30">
              <div className="absolute inset-x-4 bottom-2.5 flex justify-center pointer-events-none">
              <div className="agent-bar-in pointer-events-auto flex items-center gap-1.5 h-8 max-w-full pl-2 pr-1 rounded-[10px] border border-[var(--divider)] bg-[var(--bg-elevated)] shadow-[0_10px_30px_-8px_rgba(0,0,0,0.6),0_2px_6px_rgba(0,0,0,0.25)] text-xs">
                <AgentEditsStrip
                  edits={liveEdits}
                  activePath={activeTab?.path ?? null}
                  tabPulse={tabPulse}
                  onFocus={focusAndReveal}
                />
                <div className="flex items-center gap-1.5 shrink-0">
                  {pausedJump && (
                    <button
                      onClick={() => focusPath(pausedJump, true)}
                      className="h-6 px-2 rounded-md bg-[var(--accent)] text-[var(--accent-fg)] font-medium flex items-center gap-1.5 cursor-pointer hover:opacity-90"
                    >
                      Show latest
                    </button>
                  )}
                  {reviewPaths.length > 0 && (
                    <>
                      <button
                        onClick={() =>
                          openDiff(
                            activeTab && reviewPaths.includes(activeTab.path)
                              ? activeTab.path
                              : reviewPaths[reviewPaths.length - 1]
                          )
                        }
                        className="h-6 px-2 rounded-md border border-[var(--border)] bg-[var(--bg-elevated)] text-[var(--text-primary)] hover:bg-[var(--bg-hover)] flex items-center gap-1.5 cursor-pointer transition-colors"
                        title="Open the side-by-side diff"
                      >
                        <GitCompare size={12} />
                        Diff
                      </button>
                      <button
                        onClick={() => {
                          if (!undoConfirm) {
                            setUndoConfirm(true);
                            window.setTimeout(() => setUndoConfirm(false), 3000);
                          } else {
                            setUndoConfirm(false);
                            void undoAll();
                          }
                        }}
                        className={`h-6 px-2 rounded-md border flex items-center gap-1.5 cursor-pointer transition-colors ${
                          undoConfirm
                            ? 'border-[var(--removed-fg)] bg-[var(--removed-bg)] text-[var(--removed-fg)]'
                            : 'border-[var(--border)] bg-[var(--bg-elevated)] text-[var(--removed-fg)] hover:bg-[var(--removed-bg)]'
                        }`}
                        title={`Revert ${Object.keys(review).length} file${Object.keys(review).length === 1 ? '' : 's'} to before the agent's edits (you can redo):\n${Object.keys(review).join('\n')}`}
                      >
                        <RotateCcw size={12} />
                        {undoConfirm
                          ? `Confirm undo (${Object.keys(review).length})`
                          : 'Undo all'}
                      </button>
                      <button
                        onClick={keepAll}
                        className="h-6 px-2 rounded-md bg-[var(--accent)] text-[var(--accent-fg)] font-medium flex items-center gap-1.5 cursor-pointer hover:opacity-90"
                        title="Accept all agent edits"
                      >
                        <Check size={12} />
                        Keep all
                      </button>
                    </>
                  )}
                  <button
                    onClick={toggleFollow}
                    aria-pressed={followEdits}
                    className={`h-6 w-6 rounded-md border flex items-center justify-center cursor-pointer transition-colors ${
                      followEdits
                        ? 'border-[var(--border)] bg-[var(--bg-active)] text-[var(--accent)]'
                        : 'border-[var(--border)] text-[var(--text-muted)] hover:bg-[var(--bg-hover)]'
                    }`}
                    title={
                      followEdits
                        ? 'Following edits (pauses while you type or scroll). Click to turn off.'
                        : 'Follow edits is off. Click to turn on.'
                    }
                  >
                    <Crosshair size={13} />
                  </button>
                  <button
                    onClick={() => {
                      setPillDismissed(true);
                      setPausedJump(null);
                    }}
                    className="h-6 w-6 rounded-md flex items-center justify-center text-[var(--text-dim)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)] cursor-pointer"
                    title="Hide"
                  >
                    <X size={13} />
                  </button>
                </div>
              </div>
              </div>
              </div>
            )}

          {/* Bottom Terminal */}
          {(showTerminal || terminalMountedRef.current) && (
            <div className={showTerminal ? 'contents' : 'hidden'}>
              <ResizeHandle
                orientation="horizontal"
                direction={-1}
                label="Resize terminal"
                value={termLayout.height}
                min={TERMINAL.min}
                max={termLayout.max}
                onChange={setTerminalHeight}
                onReset={() => setTerminalHeight(TERMINAL.def)}
              />
              <div style={{ height: termHeight }} className="shrink-0 min-h-0 overflow-hidden">
                <Suspense
                  fallback={
                    <div className="h-full bg-[var(--bg-panel)] border-t border-[var(--border)] flex items-center justify-center text-xs text-[var(--text-dim)]">
                      Loading terminal...
                    </div>
                  }
                >
                  <TerminalPanel
                    theme={activeTheme}
                    workspacePath={workspace.path}
                    pendingCommand={pendingCmd}
                    launcherSignal={launcherSignal}
                    newShellSignal={newShellSignal}
                    newShellCwd={newShellCwd}
                    maximized={terminalMaximized}
                    onToggleMaximize={handleToggleTerminalMaximize}
                    onSendOutputToAgent={handleAskAgent}
                    onClosePanel={handleCloseTerminal}
                    visible={showTerminal}
                    onLiveTasksChange={handleLiveTasksChange}
                    focusTask={focusTask}
                  />
                </Suspense>
              </div>
            </div>
          )}
        </div>

        {/* Right Agent Panel (stays mounted while hidden so CLI agents and chats survive) */}
        {(widths.agentVisible || agentMountedRef.current) && (
          <div className={widths.agentVisible ? 'contents' : 'hidden'}>
            <ResizeHandle
              orientation="vertical"
              direction={-1}
              label="Resize agent panel"
              value={widths.agentWidth}
              min={AGENT.min}
              max={widths.agentMax}
              onChange={setAgentWidth}
              onReset={() => setAgentWidth(AGENT.def)}
            />
            <div style={{ width: widths.agentWidth }} className="shrink-0 h-full overflow-hidden">
              <Suspense fallback={null}>
              <AgentPanel
                theme={activeTheme}
                workspacePath={workspace.path}
                draftAppend={agentDraftAppend}
                activeFilePath={
                  activeTab && (activeTab.mode === 'code' || activeTab.mode === 'diff')
                    ? activeTab.path
                    : null
                }
                changedFileCount={gitStatus?.files.length ?? 0}
                changedFiles={gitStatus?.files ?? []}
                branch={gitStatus?.branch ?? ''}
                allFiles={allFiles}
                onLaunchCliAgent={() => {
                  setShowTerminal(true);
                  setLauncherSignal((n) => n + 1);
                }}
                onOpenDiff={(p) => openDiff(p)}
                onRefreshGit={refreshGit}
                onToast={showToast}
                onOpenSettings={openSettingsTab}
              />
              </Suspense>
            </div>
          </div>
        )}
      </div>

      {/* Status Bar */}
      <footer
        className="h-[26px] flex items-stretch justify-between gap-3 text-[11.5px] leading-none border-t border-[var(--divider)] bg-[var(--bg-activity)] text-[var(--text-dim)] shrink-0 select-none"
      >
        <div className="flex items-stretch min-w-0 pl-1">
          <button
            onClick={() => {
              setShowSidebar(true);
              setSidebarTab('changes');
            }}
            className="flex items-center gap-1.5 px-2 status-item"
            title={
              !gitStatus?.is_repo
                ? 'This folder is not a Git repository'
                : [
                    `Branch ${gitStatus.branch || 'HEAD (detached)'}`,
                    gitStatus.ahead > 0 && `${gitStatus.ahead} commit${gitStatus.ahead === 1 ? '' : 's'} to push`,
                    gitStatus.behind > 0 && `${gitStatus.behind} commit${gitStatus.behind === 1 ? '' : 's'} to pull`,
                    gitStatus.state && `${GIT_STATE_LABEL[gitStatus.state]} in progress`,
                  ]
                    .filter(Boolean)
                    .join('\n')
            }
          >
            <GitBranch size={12} className="shrink-0" />
            <span className="truncate max-w-[180px]">
              {gitStatus?.is_repo ? gitStatus.branch || 'HEAD' : 'No Git'}
            </span>
            {gitStatus?.is_repo && (gitStatus.ahead > 0 || gitStatus.behind > 0) && (
              <span className="flex items-center gap-1 tabular-nums opacity-80">
                {gitStatus.ahead > 0 && <span>↑{gitStatus.ahead}</span>}
                {gitStatus.behind > 0 && <span>↓{gitStatus.behind}</span>}
              </span>
            )}
            {gitStatus?.is_repo && gitStatus.state && (
              <span className="font-medium tracking-wide text-[var(--modified-fg)]">
                {GIT_STATE_LABEL[gitStatus.state].toUpperCase()}
              </span>
            )}
          </button>
          {gitStatus?.is_repo && (
            <button
              onClick={() => {
                setShowSidebar(true);
                setSidebarTab('changes');
              }}
              className="flex items-center gap-2 px-2 tabular-nums status-item"
              title={`${gitStatus.files.length} changed ${gitStatus.files.length === 1 ? 'file' : 'files'}`}
            >
              <span className="flex items-center gap-1">
                <FileCode size={12} className="shrink-0" />
                {gitStatus.files.length}
              </span>
              {(gitStatus.total_additions > 0 || gitStatus.total_deletions > 0) && (
                <span className="flex items-center gap-1.5">
                  <span className="text-[var(--added-fg)]">+{gitStatus.total_additions}</span>
                  <span className="text-[var(--danger)]">-{gitStatus.total_deletions}</span>
                </span>
              )}
            </button>
          )}
          {liveTasks.length > 0 && (
            <button
              onClick={() => {
                setShowTerminal(true);
                setFocusTask({ taskId: liveTasks[liveTasks.length - 1].taskId, n: Date.now() });
              }}
              className="flex items-center gap-1.5 px-2 min-w-0 status-item"
              title={`Running: ${liveTasks.map((t) => t.title).join(', ')}\nClick to show in the terminal`}
            >
              <span className="relative flex w-1.5 h-1.5 shrink-0">
                <span className="absolute inset-0 rounded-full bg-[var(--added-fg)] opacity-60 animate-ping [animation-duration:2s]" />
                <span className="relative w-1.5 h-1.5 rounded-full bg-[var(--added-fg)]" />
              </span>
              <span className="truncate max-w-[160px]">
                {liveTasks.length === 1 ? liveTasks[0].title : `${liveTasks.length} tasks`}
              </span>
            </button>
          )}
          {watcherLost && (
            <span
              className="flex items-center gap-1.5 px-2 text-[var(--modified-fg)]"
              title="Reconnecting to the file watcher; diffs may be stale until it is back"
            >
              <span className="w-1.5 h-1.5 rounded-full bg-[var(--modified-fg)] animate-pulse" />
              Reconnecting
            </span>
          )}
        </div>

        {/* Groups are divided by .sb-group (index.css), so a group that renders nothing leaves no
            stray divider behind. */}
        <div className="flex items-stretch pr-1 min-w-0">
          <AgentUsage />
          {activeTab?.mode === 'code' && <EditorStatusItem path={activeTab.path} />}
          {/* Zoom only earns space when it differs from 100% (shortcuts still work at any time). */}
          {Math.round(zoom * 100) !== 100 && (
            <div
              className="sb-group group flex items-stretch"
              title={`Zoom (${shortcutLabel('zoomIn')} / ${shortcutLabel('zoomOut')} / ${shortcutLabel('zoomReset')})`}
            >
              <button
                onClick={() => adjustZoom((z) => z - ZOOM_STEP)}
                className="px-1.5 flex items-center opacity-0 group-hover:opacity-80 hover:!opacity-100 status-item"
                aria-label="Zoom out"
              >
                <Minus size={11} />
              </button>
              <button
                onClick={() => adjustZoom(1.0)}
                className="px-1 flex items-center tabular-nums status-item"
                title="Reset zoom to 100%"
              >
                {Math.round(zoom * 100)}%
              </button>
              <button
                onClick={() => adjustZoom((z) => z + ZOOM_STEP)}
                className="px-1.5 flex items-center opacity-0 group-hover:opacity-80 hover:!opacity-100 status-item"
                aria-label="Zoom in"
              >
                <Plus size={11} />
              </button>
            </div>
          )}
        </div>
      </footer>

      {/* Toast Notification */}
      {toast && <Toast key={toast.id} toast={toast} onDismiss={() => setToast((cur) => (cur?.id === toast.id ? null : cur))} />}

      {/* Quick Open Modal */}
      {quickOpenVisible && (
        <Suspense fallback={null}>
          <QuickOpen
            open={quickOpenVisible}
            files={allFiles}
            themes={themes}
            tasks={rankedTasks}
            onClose={() => setQuickOpenVisible(false)}
            onSelectFile={(p) => openFile(p)}
            onSelectTheme={(id) => selectTheme(id)}
            onRunTask={handleRunTask}
          />
        </Suspense>
      )}
    </div>
    </AgentSettingsProvider>
  );
}

export default App;
