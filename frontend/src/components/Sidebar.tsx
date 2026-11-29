import React, { Suspense, lazy, useRef } from 'react';
import {
  Files,
  GitBranch,
  Keyboard,
  Rocket,
  Search,
} from 'lucide-react';
import { useKeybindings, withShortcut } from '../keybindings';
import { UpdateButton } from './UpdateButton';
import type { CommitFileChange, GitStatusRes } from '../types';
const FileExplorer = lazy(() => import('./FileExplorer').then((m) => ({ default: m.FileExplorer })));
const SearchPane = lazy(() => import('./SearchPane').then((m) => ({ default: m.SearchPane })));
import { SourceControlPane } from './SourceControlPane';

export type SidebarTab = 'changes' | 'explorer' | 'search';

interface SidebarProps {
  activeTab: SidebarTab;
  onTabChange: (t: SidebarTab) => void;
  gitStatus: GitStatusRes | null;
  selectedPath: string | null;
  selectedTabId: string | null;
  workspacePath: string;
  onOpenDiff: (path: string, staged?: boolean) => void;
  onOpenFile: (path: string, line?: number, col?: number, colEnd?: number) => void;
  onOpenCommitDiff: (
    commit: { hash: string; short_hash: string; subject: string; author: string; date: string },
    file: CommitFileChange,
    allFiles: CommitFileChange[]
  ) => void;
  onOpenCompareDiff: (
    commit: { hash: string; short_hash: string; subject: string },
    file: CommitFileChange,
    allFiles: CommitFileChange[]
  ) => void;
  onOpenGraphTab: (selectedHash?: string) => void;
  onRefreshGit: () => Promise<void>;
  onToast: (msg: string, isError?: boolean) => void;
  fsVersion: number;
  onAskAgent: (text: string) => void;
  /** Open a new integrated terminal in a workspace-relative folder ('' = root). */
  onOpenTerminal?: (cwd: string) => void;
  /** Open the Keyboard Shortcuts tab. */
  onOpenShortcuts: () => void;
  /** Open the Releases page (an editor tab, not a sidebar view). */
  onOpenRelease: () => void;
  /** The Releases tab is the active editor tab. */
  releaseActive?: boolean;
  /** path -> pulse key for files an agent just changed. */
  recentPaths?: Record<string, number>;
  /** Render only the icon rail (panel collapsed) so the icons stay reachable. */
  railOnly?: boolean;
}

export const Sidebar: React.FC<SidebarProps> = ({
  activeTab,
  onTabChange,
  gitStatus,
  selectedPath,
  selectedTabId,
  workspacePath,
  onOpenDiff,
  onOpenFile,
  onOpenCommitDiff,
  onOpenCompareDiff,
  onOpenGraphTab,
  onRefreshGit,
  onToast,
  fsVersion,
  onAskAgent,
  onOpenTerminal,
  onOpenShortcuts,
  onOpenRelease,
  releaseActive = false,
  recentPaths,
  railOnly = false,
}) => {
  const totalChanged = gitStatus?.files.length ?? 0;
  useKeybindings(); // refresh tooltips when shortcuts are rebound
  const seen = useRef({ explorer: false, search: false });
  if (activeTab === 'explorer') seen.current.explorer = true;
  if (activeTab === 'search') seen.current.search = true;

  return (
    <div className="flex h-full bg-[var(--bg-sidebar)] border-r border-[var(--border)] select-none">
      {/* Slim Activity Bar */}
      <div className="w-12 bg-[var(--bg-activity)] border-r border-[var(--border)] flex flex-col items-center py-2.5 gap-2 shrink-0">
        <button
          onClick={() => onTabChange('changes')}
          className={`relative w-9 h-9 flex items-center justify-center rounded-lg cursor-pointer transition-colors ${
            activeTab === 'changes'
              ? 'text-[var(--text-primary)] bg-[var(--bg-active)]'
              : 'text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)]'
          }`}
          title={withShortcut('Source Control & Git Graph', 'showSourceControl')}
        >
          {activeTab === 'changes' && (
            <span className="absolute -left-1.5 top-2 bottom-2 w-[3px] rounded-r bg-[var(--accent)]" />
          )}
          <GitBranch size={19} />
          {totalChanged > 0 && (
            <span className="absolute -bottom-0.5 -right-0.5 min-w-[17px] h-[17px] px-1 rounded-full bg-[var(--accent)] text-[var(--accent-fg)] text-[10px] font-bold leading-none flex items-center justify-center ring-2 ring-[var(--bg-activity)] tabular-nums">
              {totalChanged > 99 ? '99+' : totalChanged}
            </span>
          )}
        </button>

        <button
          onClick={() => onTabChange('explorer')}
          className={`relative w-9 h-9 flex items-center justify-center rounded-lg cursor-pointer transition-colors ${
            activeTab === 'explorer'
              ? 'text-[var(--text-primary)] bg-[var(--bg-active)]'
              : 'text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)]'
          }`}
          title={withShortcut('File Explorer', 'showExplorer')}
        >
          {activeTab === 'explorer' && (
            <span className="absolute -left-1.5 top-2 bottom-2 w-[3px] rounded-r bg-[var(--accent)]" />
          )}
          <Files size={19} />
        </button>

        <button
          onClick={() => onTabChange('search')}
          className={`relative w-9 h-9 flex items-center justify-center rounded-lg cursor-pointer transition-colors ${
            activeTab === 'search'
              ? 'text-[var(--text-primary)] bg-[var(--bg-active)]'
              : 'text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)]'
          }`}
          title={withShortcut('Search in Files', 'showSearch')}
        >
          {activeTab === 'search' && (
            <span className="absolute -left-1.5 top-2 bottom-2 w-[3px] rounded-r bg-[var(--accent)]" />
          )}
          <Search size={19} />
        </button>

        <button
          onClick={onOpenRelease}
          className={`relative w-9 h-9 flex items-center justify-center rounded-lg cursor-pointer transition-colors ${
            releaseActive
              ? 'text-[var(--text-primary)] bg-[var(--bg-active)]'
              : 'text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)]'
          }`}
          title={withShortcut('Releases', 'openReleases')}
          aria-label="Releases"
        >
          {releaseActive && (
            <span className="absolute -left-1.5 top-2 bottom-2 w-[3px] rounded-r bg-[var(--accent)]" />
          )}
          <Rocket size={19} />
        </button>

        <div className="mt-auto flex flex-col items-center gap-2">
          <UpdateButton onToast={onToast} />
          <button
            onClick={onOpenShortcuts}
            className="w-9 h-9 flex items-center justify-center rounded-lg cursor-pointer transition-colors text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
            title={withShortcut('Keyboard Shortcuts', 'openShortcuts')}
            aria-label="Keyboard Shortcuts"
          >
            <Keyboard size={19} />
          </button>
        </div>
      </div>

      {/* Sidebar Pane Content */}
      {!railOnly && (
      <div className="flex-1 min-w-0 flex flex-col overflow-hidden">
        <div className={activeTab === 'changes' ? 'flex-1 flex flex-col min-h-0' : 'hidden'}>
          <SourceControlPane
            active={activeTab === 'changes'}
            gitStatus={gitStatus}
            selectedPath={selectedPath}
            selectedCommitKey={selectedTabId}
            workspacePath={workspacePath}
            onOpenDiff={onOpenDiff}
            onOpenFile={onOpenFile}
            onOpenCommitDiff={onOpenCommitDiff}
            onOpenCompareDiff={onOpenCompareDiff}
            onOpenGraphTab={onOpenGraphTab}
            onRefreshGit={onRefreshGit}
            onToast={onToast}
            recentPaths={recentPaths}
          />
        </div>

        {/* Loaded on first visit, then kept mounted (hidden) so their state survives tab switches. */}
        {seen.current.explorer && (
        <div className={activeTab === 'explorer' ? 'flex-1 flex flex-col min-h-0' : 'hidden'}>
          <Suspense fallback={null}>
          <FileExplorer
            active={activeTab === 'explorer'}
            gitStatus={gitStatus}
            selectedPath={selectedPath}
            workspacePath={workspacePath}
            fsVersion={fsVersion}
            recentPaths={recentPaths}
            onOpenFile={(p) => onOpenFile(p)}
            onOpenDiff={onOpenDiff}
            onAskAgent={onAskAgent}
            onOpenTerminal={onOpenTerminal}
            onRefreshGit={onRefreshGit}
            onToast={onToast}
          />
          </Suspense>
        </div>
        )}

        {seen.current.search && (
        <div className={activeTab === 'search' ? 'flex-1 flex flex-col min-h-0' : 'hidden'}>
          <Suspense fallback={null}>
          <SearchPane
            active={activeTab === 'search'}
            gitStatus={gitStatus}
            fsVersion={fsVersion}
            onOpenFile={onOpenFile}
            onOpenDiff={onOpenDiff}
            onAskAgent={onAskAgent}
            onRefreshGit={onRefreshGit}
            onToast={onToast}
          />
          </Suspense>
        </div>
        )}
      </div>
      )}
    </div>
  );
};
