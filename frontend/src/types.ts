export interface WorkspaceInfo {
  path: string;
  name: string;
}

export interface TreeEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
}

export interface SearchMatch {
  path: string;
  line: number;
  column: number;
  text: string;
  /** Match ranges `[start, end)` in UTF-16 units relative to `text`. */
  ranges: [number, number][];
}

export interface SearchOptions {
  q: string;
  case_sensitive: boolean;
  whole_word: boolean;
  regex: boolean;
  include: string;
  exclude: string;
  use_gitignore: boolean;
  only_paths?: string[] | null;
}

export interface SearchRes {
  matches: SearchMatch[];
  total_matches: number;
  total_files: number;
  truncated: boolean;
}

export interface ReplaceRes {
  files_changed: number;
  replacements: number;
  skipped: string[];
}

export type TaskCategory = 'run' | 'build' | 'test' | 'check' | 'other';

export interface TaskItem {
  /** Stable id: `pkg:frontend:dev`, `custom:my-task`, `local:my-task`, `file:<path>`. */
  id: string;
  name: string;
  command: string;
  source: string;
  /** Working directory relative to the workspace root ('' = root). */
  cwd: string;
  category: TaskCategory;
  /** Backend-assigned rank; higher = more likely the primary run target. */
  score: number;
  /** Defined in .vireo/tasks.json. */
  custom: boolean;
  /** Personal task stored on this machine only. */
  local?: boolean;
  env: Record<string, string>;
  /** Ids of tasks to start together with this one (compound tasks). */
  depends_on: string[];
}

export interface TasksRes {
  tasks: TaskItem[];
  default_task: string | null;
}

/** Optional button shown inside a toast (e.g. "Redo" after an undo). */
export interface ToastAction {
  label: string;
  run: () => void;
}

export interface CheckpointFileDelta {
  path: string;
  before_blob: string | null;
  after_blob: string | null;
  additions: number;
  deletions: number;
}

export interface Checkpoint {
  id: string;
  label: string;
  tree_sha: string;
  created_at: string;
  /** "turn" is scoped to `files`; "manual" is a whole-workspace snapshot. */
  kind: 'turn' | 'manual';
  /** Only the files this turn changed. */
  files: CheckpointFileDelta[];
  /** Present once (part of) the turn was undone: what was replaced, so it can be redone. */
  redo_files: CheckpointFileDelta[] | null;
}

export interface RollbackRes {
  ok: boolean;
  stdout: string;
  stderr: string;
  restored: number;
  /** Files changed after the turn that were left alone. */
  conflicts: string[];
  checkpoint: Checkpoint | null;
}

export interface StashItem {
  index: string;
  message: string;
  date: string;
}

export interface GitFileStatus {
  path: string;
  index_status: string;
  worktree_status: string;
  staged: boolean;
  unstaged: boolean;
  untracked: boolean;
  additions: number;
  deletions: number;
  /** Unmerged path; such files are listed under Merge Conflicts, not staged/unstaged. */
  conflicted?: boolean;
}

export type ConflictKind =
  | 'both_modified'
  | 'both_added'
  | 'deleted_by_us'
  | 'deleted_by_them'
  | 'added_by_us'
  | 'added_by_them'
  | 'both_deleted'
  | 'none';

export interface ConflictSide {
  label: string;
  detail: string;
  role: string;
}

export interface ConflictContext {
  state: GitStatusRes['state'];
  /** Index stage 2 (git's "ours"). During a rebase this is the upstream, not your commit. */
  current: ConflictSide;
  /** Index stage 3 (git's "theirs"). During a rebase this is your commit being replayed. */
  incoming: ConflictSide;
  step: [number, number] | null;
}

export interface ConflictFile {
  path: string;
  kind: ConflictKind;
  markers: number;
  binary: boolean;
}

export interface ConflictsRes {
  context: ConflictContext;
  files: ConflictFile[];
}

export interface ConflictDetail {
  path: string;
  kind: ConflictKind;
  binary: boolean;
  working: string | null;
  base: string | null;
  current: string | null;
  incoming: string | null;
  context: ConflictContext;
}

export type ConflictAction = 'save' | 'mark' | 'current' | 'incoming' | 'delete' | 'restart';

export interface GitStatusRes {
  is_repo: boolean;
  branch: string;
  head_hash: string;
  ahead: number;
  behind: number;
  remote_url: string;
  state: 'cherry-pick' | 'merge' | 'revert' | 'rebase' | null;
  files: GitFileStatus[];
  total_additions: number;
  total_deletions: number;
  checkpoints: Checkpoint[];
  stashes: StashItem[];
  /** Fingerprint of git refs, HEAD, config, fetch state, stashes, and merge/rebase state. */
  refs_fingerprint?: string;
}

export interface GenerateMessageRes {
  ok: boolean;
  message: string;
  code: 'copilot_missing' | 'copilot_unauthenticated' | 'no_changes' | 'failed' | '';
  error: string;
}

export interface GithubStatusRes {
  installed: boolean;
  authenticated: boolean;
  login: string;
}

export interface GitDiffRes {
  path: string;
  staged: boolean;
  original: string;
  modified: string;
  patch: string;
  binary: boolean;
  /** A side is too big to diff in the viewer; `original` / `modified` are empty. */
  too_large?: boolean;
  /** For binary / oversized files: where each side's bytes can be fetched (null = no such side). */
  blobs?: { original: BlobRef | null; modified: BlobRef | null };
}

export interface BlobRef {
  /** `worktree`, `index`, or a git revision. */
  rev: string;
  path: string;
  size: number | null;
  version?: number;
}

export interface GitRef {
  name: string;
  kind: 'head' | 'local' | 'remote' | 'tag';
  is_current: boolean;
}

export interface CommitLogItem {
  hash: string;
  short_hash: string;
  parents: string[];
  refs: GitRef[];
  message: string;
  author: string;
  author_email: string;
  date: string;
  iso_date: string;
  timestamp: number;
  is_head: boolean;
}

export interface CommitLogRes {
  commits: CommitLogItem[];
  has_more: boolean;
  head_hash: string;
}

export interface CommitFileChange {
  path: string;
  old_path?: string | null;
  status: string;
  additions: number;
  deletions: number;
  binary: boolean;
}

export interface CommitDetailRes {
  hash: string;
  short_hash: string;
  parents: string[];
  refs: GitRef[];
  subject: string;
  body: string;
  author: string;
  author_email: string;
  date: string;
  iso_date: string;
  files: CommitFileChange[];
  total_additions: number;
  total_deletions: number;
}

export interface BranchInfo {
  name: string;
  kind: 'local' | 'remote';
  is_current: boolean;
  upstream: string;
  ahead: number;
  behind: number;
  upstream_gone: boolean;
  timestamp: number;
  relative_date: string;
  subject: string;
}

export interface BranchesRes {
  current: string;
  branches: string[];
  remote_branches: string[];
  /** Newer backends only; newest commit first */
  details?: BranchInfo[];
  upstream?: string;
  upstream_gone?: boolean;
  detached?: boolean;
  head_short?: string;
  default_branch?: string;
  remotes?: string[];
  last_fetched?: number | null;
}

export interface CommandRes {
  ok: boolean;
  stdout: string;
  stderr: string;
}

export interface OpenTab {
  id: string;
  path: string;
  mode: 'diff' | 'code' | 'commit-diff' | 'compare-diff' | 'graph' | 'settings' | 'shortcuts' | 'release' | 'merge';
  staged?: boolean;
  line?: number;
  col?: number;
  colEnd?: number;
  jumpKey?: number;
  commitHash?: string;
  commitShortHash?: string;
  commitSubject?: string;
  commitAuthor?: string;
  commitDate?: string;
  oldPath?: string | null;
  commitFiles?: CommitFileChange[];
}

export interface AgentConfig {
  provider:
    | 'openai'
    | 'anthropic'
    | 'gemini'
    | 'ollama'
    | 'claude-cli'
    | 'codex-cli'
    | 'copilot-cli';
  baseUrl: string;
  apiKey: string;
  model: string;
  autoCheckpoint: boolean;
  /** Installed CLI providers only. Defaults to 'auto_edit'. */
  permissionMode?: PermissionMode;
}

export type PermissionMode = 'ask' | 'auto_edit' | 'full_access';

/** A tool-approval prompt from a running Claude Code turn, shown inline until answered. */
export interface PermissionRequest {
  turn_id: string;
  request_id: string;
  tool: string;
  summary: string;
  input: Record<string, unknown>;
  /** Rule saved when the user picks "always allow in this thread". */
  rule: string;
}

/** An entry of the composer's `/` palette, discovered from the running agent session. */
export interface SlashCommand {
  /** Without the leading slash. */
  name: string;
  description: string;
  /** Argument hint such as `<file>`. */
  hint?: string;
  source: 'builtin' | 'skill' | 'project' | 'user' | string;
}

export interface QuestionOption {
  label: string;
  description: string;
}

export interface AgentQuestion {
  /** Key of the answer sent back to the agent. */
  id: string;
  header: string;
  question: string;
  options: QuestionOption[];
  multi_select: boolean;
  /** The user may type a free-form answer instead of picking an option. */
  allow_other: boolean;
  secret: boolean;
}

/** Multiple-choice questions from a running agent turn, shown inline until answered. */
export interface QuestionRequest {
  turn_id: string;
  request_id: string;
  questions: AgentQuestion[];
}

/** Result of warming a thread's agent session. */
export interface SessionPrepareRes {
  resume_id: string | null;
  resumed?: boolean;
  commands: SlashCommand[];
}

export interface ToolCallTrace {
  id: string;
  name: string;
  args: Record<string, unknown>;
  result?: string;
  /** Client-side timing (epoch ms), stamped when the call and its result arrive. */
  startedAt?: number;
  endedAt?: number;
}

/** Chronological layout of an assistant turn: prose and tool runs in the order they happened. */
export type MessagePart = { kind: 'text'; text: string } | { kind: 'tools'; ids: string[] };

export interface UiChatMessage {
  id: string;
  role: 'user' | 'assistant';
  content: string;
  tools?: ToolCallTrace[];
  /** Assistant turns: render order. Older saved threads lack it and fall back to tools-then-text. */
  parts?: MessagePart[];
  checkpoint?: Checkpoint;
  error?: string;
  streaming?: boolean;
  /** User turns: context attached by the composer (shown as badges, never as raw text). */
  ctxFiles?: string[];
  ctxChanges?: number;
  /** User turns: number of pasted images attached (the paths ride in the prompt, not the bubble). */
  ctxImages?: number;
  /** Assistant turns: timing (epoch ms) for the "Thought for Ns" row. */
  startedAt?: number;
  firstOutputAt?: number;
  /** Engine label ("Claude Code · sonnet") the turn ran on, for the turn header. */
  engine?: string;
  endedAt?: number;
}

export interface LocalModelsInfo {
  ollama: { running: boolean; models: string[] };
  /** Model slugs listed in the user's Codex install. */
  codex: string[];
}

export interface CliToolStatus {
  id: string;
  label: string;
  cmd: string;
  installed: boolean;
  path?: string | null;
  install_hint: string;
}

export type SteerMode = 'steer' | 'now';
export type SteerDelivery = 'mid_turn' | 'continuation' | 'preempted';

export interface SteerAppliedEvent {
  steer_id: string;
  text: string;
  delivery: SteerDelivery;
}

export interface SteerCancelledEvent {
  steer_id: string;
  reason: 'user_cancelled' | 'turn_failed' | 'stopped' | string;
}

export interface SteerRes {
  accepted: boolean;
  steer_id?: string;
  turn_id?: string;
  reason?: string;
}

// ---- Releases (`vx release` engine) ----

export interface ReleaseManifest {
  path: string;
  kind: string;
  stack: string;
  version: string | null;
  note: string | null;
}

export interface ReleaseStatus {
  version: string;
  latest_tag: string | null;
  latest_stable: string | null;
  tag_prefix: string;
  branch: string | null;
  dirty: number;
  stacks: string[];
  manifests: ReleaseManifest[];
  drift: string[];
  commits_since: number;
  breaking: number;
  feats: number;
  fixes: number;
  unconventional?: number;
  suggested: { bump: string; version: string | null; reason: string };
  bumps: Record<string, string>;
  ci_workflows: string[];
  ci_reads_notes?: boolean;
  ci_notes_source?: string | null;
  ci_notes_warning?: string | null;
  mode: 'ci' | 'gh' | 'local';
  repo: string | null;
  notes_path: string;
  notes_exists: boolean;
  config: boolean;
  /** Uncommitted tracked files (first 20). */
  dirty_files: string[];
  /** Most recent release tags, newest first. */
  releases: ReleaseTag[];
  /** Explicit target requested via `version` (notes/next commands describe this version). */
  target?: string | null;
  /** Draft notes already written for a version other than the commit-based suggestion. */
  existing_notes?: string | null;
  /** Pre-1.0 hint: the minor bump comes from few `feat` commits among many fixes. */
  patch_note?: string | null;
}

export interface ReleaseTag {
  tag: string;
  version: string;
  prerelease: boolean;
  date: string | null;
  commit: string | null;
}

/** One entry of the release activity log (Releases page, agents over MCP, or `vx release`). */
export interface ReleaseActivity {
  id: string;
  ts: number;
  source: 'ui' | 'agent' | 'cli';
  action: 'preflight' | 'notes' | 'bump' | 'publish' | 'verify';
  phase: 'running' | 'done';
  ok?: boolean;
  dry_run?: boolean;
  version?: string | null;
  tag?: string | null;
  summary?: string;
  url?: string | null;
  path?: string | null;
  /** ReleaseReport (preflight/verify) or ReleaseOutcome (publish). */
  detail?: ReleaseReport | ReleaseOutcome | null;
}

export interface ReleaseCheck {
  id: string;
  status: 'ok' | 'warn' | 'fail' | 'skip';
  label: string;
  detail: string;
}

export interface ReleaseReport {
  version: string;
  tag: string;
  ok: boolean;
  checks: ReleaseCheck[];
  /** `verify` only: nothing is wrong yet, but CI or the GitHub release has not finished. */
  pending?: boolean;
  /** Where to follow a pending release (the CI run, or the repo's Actions page). */
  ci_url?: string | null;
  /** What to do next while pending. */
  next_step?: string | null;
}

export interface ReleaseChange {
  line: number;
  before: string;
  after: string;
}

export interface ReleaseFileChange {
  path: string;
  kind: string;
  from: string | null;
  to: string;
  changes: ReleaseChange[];
}

export interface ReleaseOutcome {
  ok: boolean;
  dry_run: boolean;
  version: string;
  tag: string;
  mode: string;
  preflight: ReleaseCheck[];
  steps: ReleaseCheck[];
  files: ReleaseFileChange[];
  notes_path: string | null;
  url: string | null;
}

export interface ReleaseBody {
  tag: string;
  source: 'github' | 'file' | 'none';
  markdown: string;
}

export interface ReleaseNotesRes {
  version: string;
  tag: string;
  markdown: string;
  commits: number;
  compare_url: string | null;
  written: string | null;
  messages: string[];
  tag_exists?: boolean;
  range?: string;
  unconventional?: number;
  warnings?: string[];
  diff_stat?: string | null;
}

export interface ReleaseRunOpts {
  tag?: string;
  version?: string;
  dry_run?: boolean;
  skip_tests?: boolean;
  write?: boolean;
  changelog?: boolean;
  notes_file?: string;
  publish?: boolean;
  no_push?: boolean;
  only?: string[];
  assets?: string[];
}
