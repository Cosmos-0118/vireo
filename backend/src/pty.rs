use crate::state::AppState;
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use futures_util::{SinkExt, StreamExt};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify};

/// Output kept per session so a reconnecting client can rebuild its screen. 1 MiB is well past
/// what the frontend's 1500–3000 line scrollback holds, even for ANSI-heavy agent TUIs.
const REPLAY_CAP: usize = 1024 * 1024;
/// Extra bytes kept beyond `REPLAY_CAP` before the ring is trimmed.
const REPLAY_SLACK: usize = 256 * 1024;
/// Largest single WebSocket output frame.
const MAX_FRAME: usize = 64 * 1024;
/// Bytes a client may have in flight (sent but not yet written by xterm) before we pause.
/// Tight enough that xterm.js never accumulates a multi-second ANSI parse backlog.
const ACK_WINDOW: u64 = 128 * 1024;
/// The PTY reader pauses when an active attached client is this far behind.
const FLOOD_LIMIT: u64 = 1024 * 1024;
/// A client that has not advanced/acked within this window (e.g. occluded WebView2) stops
/// back-pressuring the child process so background builds and CLI agents never stall.
const CLIENT_ACTIVE_WINDOW_MS: u64 = 2_000;
/// Short burst-coalescing window on live output so rapid ConPTY micro-reads collapse into one
/// WebSocket frame without adding latency to interactive typing.
const COALESCE_WINDOW: Duration = Duration::from_millis(4);
/// Streams idle longer than this flush their first chunk immediately (0 ms echo latency).
const IDLE_FLUSH_THRESHOLD: Duration = Duration::from_millis(12);
/// Most detached (no client attached) sessions kept alive at once.
const MAX_DETACHED: usize = 4;
/// Sessions with no attached client for this long are killed.
const DETACHED_TTL: Duration = Duration::from_secs(30 * 60);
/// Finished `once` sessions kept for replay (see `finished`).
const MAX_FINISHED: usize = 8;

#[derive(Deserialize)]
pub struct PtyQuery {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub cmd: Option<String>,
    /// Stable client-chosen session id; reconnecting with the same id re-attaches to the shell.
    pub sid: Option<String>,
    /// Working directory relative to the workspace root (tasks run inside sub-packages).
    pub cwd: Option<String>,
    /// JSON object of extra environment variables for the spawned shell.
    pub env: Option<String>,
    /// Hold the session without streaming it: the client's tab exists but its emulator was
    /// freed. Keeps the shell from being reaped as detached and reports its exit; never spawns.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub parked: Option<bool>,
    /// Run `cmd` and end the session when it finishes (Run tasks), instead of leaving an
    /// interactive shell behind. The close frame then carries the exit code.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub once: Option<bool>,
}

/// Query flags arrive as strings; accept `1`/`true`/`yes`/`on` instead of rejecting the whole
/// WebSocket upgrade (a 400 there looks like a dropped backend to the client).
fn lenient_bool<'de, D>(d: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(d)?;
    Ok(raw.map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")))
}

/// Per-session spawn options beyond the shell command: sub-directory and environment.
#[derive(Default, Clone)]
struct SpawnExtra {
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
    once: bool,
}

impl SpawnExtra {
    fn apply(&self, c: &mut CommandBuilder) {
        if let Some(dir) = &self.cwd {
            c.cwd(dir);
        }
        for (k, v) in &self.env {
            c.env(k, v);
        }
    }

    fn from_query(workspace: &Path, q: &PtyQuery) -> Self {
        let cwd = q
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != ".")
            .and_then(|rel| crate::state::resolve_safe_path(workspace, rel).ok())
            .filter(|p| p.is_dir());
        let env = q
            .env
            .as_deref()
            .and_then(|raw| serde_json::from_str::<std::collections::HashMap<String, String>>(raw).ok())
            .map(|m| {
                m.into_iter()
                    .filter(|(k, _)| {
                        !k.is_empty()
                            && k.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self { cwd, env, once: q.once == Some(true) && q.cmd.as_deref().is_some_and(|c| !c.trim().is_empty()) }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientPtyMsg {
    Input { data: String },
    Resize { cols: u16, rows: u16 },
    /// Cumulative bytes of output this connection has finished writing into xterm.
    Ack { bytes: u64 },
    Kill,
}

#[derive(Deserialize)]
pub struct KillQuery {
    pub sid: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CliToolStatus {
    pub id: String,
    pub label: String,
    pub cmd: String,
    pub installed: bool,
    pub path: Option<String>,
    pub install_hint: String,
}

struct CliToolSpec {
    id: &'static str,
    label: &'static str,
    cmd: &'static str,
    alt_cmds: &'static [&'static str],
    win_install: &'static str,
    unix_install: &'static str,
}

impl CliToolSpec {
    fn all_cmds(&self) -> impl Iterator<Item = &'static str> + '_ {
        std::iter::once(self.cmd).chain(self.alt_cmds.iter().copied())
    }
}

const KNOWN_CLI_TOOLS: &[CliToolSpec] = &[
    CliToolSpec {
        id: "antigravity",
        label: "Antigravity",
        cmd: "agy",
        alt_cmds: &[],
        win_install: "irm https://antigravity.google/cli/install.ps1 | iex",
        unix_install: "curl -fsSL https://antigravity.google/cli/install.sh | bash",
    },
    CliToolSpec {
        id: "claude",
        label: "Claude Code",
        cmd: "claude",
        alt_cmds: &[],
        win_install: "irm https://claude.ai/install.ps1 | iex",
        unix_install: "curl -fsSL https://claude.ai/install.sh | bash",
    },
    CliToolSpec {
        id: "codex",
        label: "Codex",
        cmd: "codex",
        alt_cmds: &[],
        win_install: "npm install -g @openai/codex",
        unix_install: "npm install -g @openai/codex",
    },
    CliToolSpec {
        id: "gemini",
        label: "Gemini CLI",
        cmd: "gemini",
        alt_cmds: &[],
        win_install: "npm install -g @google/gemini-cli",
        unix_install: "npm install -g @google/gemini-cli",
    },
    CliToolSpec {
        id: "opencode",
        label: "OpenCode",
        cmd: "opencode",
        alt_cmds: &[],
        win_install: "npm install -g opencode-ai",
        unix_install: "curl -fsSL https://opencode.ai/install | bash",
    },
    CliToolSpec {
        id: "cursor",
        label: "Cursor CLI",
        cmd: "cursor-agent",
        alt_cmds: &["agent"],
        win_install: "irm 'https://cursor.com/install?win32=true' | iex",
        unix_install: "curl https://cursor.com/install -fsS | bash",
    },
    CliToolSpec {
        id: "copilot",
        label: "GitHub Copilot",
        cmd: "copilot",
        alt_cmds: &[],
        win_install: "winget install GitHub.Copilot",
        unix_install: "npm install -g @github/copilot",
    },
    CliToolSpec {
        id: "amp",
        label: "Amp",
        cmd: "amp",
        alt_cmds: &[],
        win_install: "npm install -g @ampcode/cli",
        unix_install: "curl -fsSL https://ampcode.com/install.sh | bash",
    },
    CliToolSpec {
        id: "qwen",
        label: "Qwen Code",
        cmd: "qwen",
        alt_cmds: &[],
        win_install: "npm install -g @qwen-code/qwen-code@latest",
        unix_install: "npm install -g @qwen-code/qwen-code@latest",
    },
    CliToolSpec {
        id: "aider",
        label: "Aider",
        cmd: "aider",
        alt_cmds: &[],
        win_install: "pip install aider-chat",
        unix_install: "pip install aider-chat",
    },
    CliToolSpec {
        id: "cline",
        label: "Cline",
        cmd: "cline",
        alt_cmds: &[],
        win_install: "npm install -g cline",
        unix_install: "npm install -g cline",
    },
    CliToolSpec {
        id: "kilo",
        label: "Kilo Code",
        cmd: "kilo",
        alt_cmds: &["kilocode"],
        win_install: "npm install -g @kilocode/cli",
        unix_install: "npm install -g @kilocode/cli",
    },
    CliToolSpec {
        id: "goose",
        label: "Goose",
        cmd: "goose",
        alt_cmds: &[],
        win_install: "irm https://github.com/aaif-goose/goose/releases/download/stable/download_cli.ps1 | iex",
        unix_install: "curl -fsSL https://github.com/aaif-goose/goose/releases/download/stable/download_cli.sh | bash",
    },
    CliToolSpec {
        id: "kiro",
        label: "Kiro",
        cmd: "kiro-cli",
        alt_cmds: &[],
        win_install: "curl -fsSL https://cli.kiro.dev/install | bash",
        unix_install: "curl -fsSL https://cli.kiro.dev/install | bash",
    },
];

const PATH_ENV_TTL: Duration = Duration::from_secs(60);

static PATH_ENV_CACHE: Mutex<Option<(Instant, OsString)>> = Mutex::new(None);
static PATH_COMPUTE_LOCK: Mutex<()> = Mutex::new(());
static CLI_TOOLS_CACHE: Mutex<Option<(Instant, Vec<CliToolStatus>)>> = Mutex::new(None);
static CLI_TOOLS_COMPUTE_LOCK: Mutex<()> = Mutex::new(());

/// PATH extended with the usual CLI-tool install locations. Cached for `PATH_ENV_TTL` with
/// single-flight coalescing so concurrent startup callers share one scan.
pub fn augmented_path_env() -> OsString {
    if let Some((at, p)) = PATH_ENV_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if at.elapsed() < PATH_ENV_TTL {
            return p.clone();
        }
    }
    let _guard = PATH_COMPUTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, p)) = PATH_ENV_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if at.elapsed() < PATH_ENV_TTL {
            return p.clone();
        }
    }
    let p = compute_augmented_path_env();
    *PATH_ENV_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), p.clone()));
    p
}

/// Drop every cached PATH / CLI-tool lookup so the next call rescans the disk.
pub fn invalidate_path_caches() {
    *PATH_ENV_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *CLI_TOOLS_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn has_fallback_dirs(cmd: &str) -> bool {
    matches!(cmd, "claude" | "codex" | "agy" | "cursor-agent" | "agent" | "copilot")
}

fn compute_augmented_path_env() -> OsString {
    let existing_raw = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    // Apps opened from Finder/Dock get launchd's bare PATH. Put the user's login-shell PATH
    // first so git/rg/gh/agents resolve the same way they do in their terminal.
    #[cfg(target_os = "macos")]
    for d in login_shell_path() {
        push_unique_dir(&mut dirs, d);
    }
    for d in std::env::split_paths(&existing_raw) {
        push_unique_dir(&mut dirs, d);
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            candidates.push(profile.join(".local").join("bin"));
            candidates.push(profile.join(".gemini").join("antigravity").join("bin"));
            candidates.push(profile.join(".opencode").join("bin"));
            candidates.push(profile.join(".amp").join("bin"));
            candidates.push(profile.join(".kiro").join("bin"));
            candidates.push(profile.join(".bun").join("bin"));
            candidates.push(profile.join(".volta").join("bin"));
            candidates.push(profile.join(".cargo").join("bin"));
            candidates.push(profile.join("scoop").join("shims"));
            candidates.push(profile.join("scoop").join("persist").join("nodejs-lts").join("bin"));
            candidates.push(profile.join("scoop").join("apps").join("nodejs-lts").join("current").join("bin"));
            candidates.push(profile.join("scoop").join("persist").join("nodejs").join("bin"));
            candidates.push(profile.join("scoop").join("apps").join("nodejs").join("current").join("bin"));
        }
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            candidates.push(appdata.join("Antigravity").join("bin"));
            candidates.push(appdata.join("npm"));
            for py in ["Python313", "Python312", "Python311"] {
                candidates.push(appdata.join("Python").join(py).join("Scripts"));
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            candidates.push(local.join("Microsoft").join("WinGet").join("Links"));
            candidates.push(local.join("agy").join("bin"));
            candidates.push(local.join("cursor-agent"));
            candidates.push(local.join("pnpm"));
            for py in ["Python313", "Python312", "Python311"] {
                candidates.push(local.join("Programs").join("Python").join(py).join("Scripts"));
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            candidates.push(home.join(".local").join("bin"));
            candidates.push(home.join(".gemini").join("antigravity").join("bin"));
            candidates.push(home.join(".opencode").join("bin"));
            candidates.push(home.join(".amp").join("bin"));
            candidates.push(home.join(".kiro").join("bin"));
            candidates.push(home.join(".bun").join("bin"));
            candidates.push(home.join(".volta").join("bin"));
            candidates.push(home.join(".cargo").join("bin"));
            candidates.push(home.join(".npm-global").join("bin"));
        }
        candidates.push(PathBuf::from("/opt/homebrew/bin"));
        candidates.push(PathBuf::from("/usr/local/bin"));
    }

    for cand in candidates {
        if cand.is_dir() {
            push_unique_dir(&mut dirs, cand);
        }
    }

    // Agent CLIs that ship inside desktop apps / IDE extensions live in version- or
    // hash-named folders that are never on PATH. Only probe the few tools that actually have
    // bundle fallback locations instead of scanning all 14 tools across every PATH dir.
    for spec in KNOWN_CLI_TOOLS {
        if !spec.all_cmds().any(has_fallback_dirs) {
            continue;
        }
        if spec.all_cmds().any(|c| find_in_dirs(c, dirs.iter().cloned()).is_some()) {
            continue;
        }
        for c in spec.all_cmds().filter(|c| has_fallback_dirs(c)) {
            if let Some(found) = find_in_dirs(c, fallback_tool_dirs(c)) {
                if let Some(parent) = found.parent() {
                    push_unique_dir(&mut dirs, parent.to_path_buf());
                }
                break;
            }
        }
    }

    // `vx` (Vireo's token-lean code tools) ships next to the main executable.
    if let Some(dir) = vx_dir() {
        push_unique_dir(&mut dirs, dir);
    }

    std::env::join_paths(dirs).unwrap_or(existing_raw)
}

/// The PATH a login shell sets up (Homebrew, nvm, pyenv, ... from ~/.zprofile / ~/.zshrc), read
/// once per launch. Runs on the startup PATH thread, never on the UI path; gives up after 3 s so a
/// slow or interactive shell config cannot stall tool lookups.
#[cfg(target_os = "macos")]
fn login_shell_path() -> Vec<PathBuf> {
    static CACHE: OnceLock<Vec<PathBuf>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            const MARK: &str = "__VIREO_PATH__";
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
            let Ok(mut child) = std::process::Command::new(&shell)
                .args(["-ilc", &format!("printf '{MARK}%s{MARK}' \"$PATH\"")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            else {
                return Vec::new();
            };
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Vec::new();
                    }
                }
            }
            let mut out = String::new();
            if let Some(mut stdout) = child.stdout.take() {
                let _ = stdout.read_to_string(&mut out);
            }
            out.split(MARK)
                .nth(1)
                .map(|p| std::env::split_paths(p).filter(|d| d.is_absolute()).collect())
                .unwrap_or_default()
        })
        .clone()
}

#[derive(Serialize)]
pub struct ShellInfo {
    /// Display name for a plain terminal tab ("zsh", "bash", "pwsh").
    pub name: String,
}

pub fn default_shell_name() -> String {
    // Short executable name, matching what `spawn` actually starts: pwsh (PowerShell 7) when it
    // is on PATH, otherwise Windows PowerShell. Cached: the PATH scan only needs to run once.
    #[cfg(windows)]
    {
        static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        NAME.get_or_init(|| {
            let pwsh = find_command_in_path("pwsh.exe", &augmented_path_env()).is_some();
            if pwsh { "pwsh" } else { "powershell" }.to_string()
        })
        .clone()
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| Path::new(&s).file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "bash".to_string())
    }
}

/// `GET /api/terminal/shell`: what a new terminal tab runs, for its tab title.
pub async fn shell_info() -> Json<ShellInfo> {
    Json(ShellInfo {
        name: default_shell_name(),
    })
}

/// Directory holding the `vx` helper binary (next to this executable), if it was built.
pub fn vx_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let name = if cfg!(windows) { "vx.exe" } else { "vx" };
    dir.join(name).is_file().then_some(dir)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches(['\\', '/']))
    } else {
        a == b
    }
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, cand: PathBuf) {
    if !dirs.iter().any(|d| same_dir(d, &cand)) {
        dirs.push(cand);
    }
}

/// Existing child directories of `dir` (optionally filtered by lowercase name prefix before
/// calling `metadata()`), most recently modified first.
fn subdirs_newest_filtered(dir: &Path, prefix: Option<&str>) -> Vec<PathBuf> {
    let mut v: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            if let Some(pref) = prefix {
                let name = e.file_name();
                if !name.to_string_lossy().to_ascii_lowercase().starts_with(pref) {
                    return false;
                }
            }
            e.file_type().map(|t| t.is_dir()).unwrap_or(false)
        })
        .map(|e| {
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (mtime, e.path())
        })
        .collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.0));
    v.into_iter().map(|(_, p)| p).collect()
}

fn subdirs_newest(dir: &Path) -> Vec<PathBuf> {
    subdirs_newest_filtered(dir, None)
}

/// Directories to probe, newest first, when `cmd` is not reachable through PATH.
fn fallback_tool_dirs(cmd: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let env_dir = |name: &str| std::env::var_os(name).map(PathBuf::from);

    #[cfg(windows)]
    {
        let profile = env_dir("USERPROFILE");
        let local = env_dir("LOCALAPPDATA");
        let roaming = env_dir("APPDATA");

        if let Some(local) = &local {
            out.push(local.join("Microsoft").join("WinGet").join("Links"));
        }
        match cmd {
            "claude" => {
                // Claude desktop bundles the Claude Code CLI: <root>/claude-code/<version>/<hash>/claude.exe
                let mut roots: Vec<PathBuf> = Vec::new();
                if let Some(local) = &local {
                    for data in subdirs_newest(&local.join("Claude-Data")) {
                        roots.push(data.join("claude-code"));
                    }
                }
                if let Some(roaming) = &roaming {
                    roots.push(roaming.join("Claude").join("claude-code"));
                }
                for root in roots {
                    for ver in subdirs_newest(&root) {
                        out.push(ver.clone());
                        out.extend(subdirs_newest(&ver));
                    }
                }
                if let Some(profile) = &profile {
                    out.push(profile.join(".claude").join("local"));
                }
                out.extend(extension_dirs(profile.as_deref(), "anthropic.claude-code-", &["resources", "native-binary"]));
            }
            "codex" => {
                // Codex desktop keeps the CLI in a hash-named folder: OpenAI/Codex/bin/<hash>/codex.exe
                if let Some(local) = &local {
                    out.extend(subdirs_newest(&local.join("OpenAI").join("Codex").join("bin")));
                }
                for bin in extension_dirs(profile.as_deref(), "openai.chatgpt-", &["bin"]) {
                    out.extend(subdirs_newest(&bin));
                    out.push(bin);
                }
            }
            "agy" => {
                if let Some(local) = &local {
                    out.push(local.join("agy").join("bin"));
                }
                if let Some(roaming) = &roaming {
                    out.push(roaming.join("Antigravity").join("bin"));
                }
                if let Some(profile) = &profile {
                    out.push(profile.join(".gemini").join("antigravity").join("bin"));
                }
            }
            "cursor-agent" | "agent" => {
                if let Some(local) = &local {
                    out.push(local.join("cursor-agent"));
                }
                if let Some(profile) = &profile {
                    out.push(profile.join(".local").join("bin"));
                }
            }
            "copilot" => {
                if let Some(local) = &local {
                    for pkg in subdirs_newest_filtered(
                        &local.join("Microsoft").join("WinGet").join("Packages"),
                        Some("github.copilot"),
                    ) {
                        out.push(pkg.clone());
                        out.extend(subdirs_newest(&pkg));
                    }
                }
            }
            _ => {}
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = env_dir("HOME") {
            match cmd {
                "claude" => out.push(home.join(".claude").join("local")),
                "agy" => {
                    out.push(home.join(".gemini").join("antigravity").join("bin"));
                    out.push(home.join(".local").join("bin"));
                }
                _ => {}
            }
        }
    }

    out.into_iter().filter(|d| d.is_dir()).collect()
}

/// `<home>/.vscode|.cursor/extensions/<prefix>*/<sub...>` directories, newest extension first.
#[cfg(windows)]
fn extension_dirs(profile: Option<&Path>, prefix: &str, sub: &[&str]) -> Vec<PathBuf> {
    let Some(profile) = profile else { return Vec::new() };
    let mut out = Vec::new();
    for ide in [".vscode", ".cursor", ".vscode-insiders", ".windsurf"] {
        for ext in subdirs_newest_filtered(&profile.join(ide).join("extensions"), Some(prefix)) {
            let mut p = ext;
            for s in sub {
                p = p.join(s);
            }
            out.push(p);
        }
    }
    out
}

/// Resolve the first matching binary from a list of candidate command names.
pub fn resolve_cli_tool_any(cmds: &[&str]) -> Option<PathBuf> {
    let path_env = augmented_path_env();
    cmds.iter().find_map(|c| find_command_in_path(c, &path_env))
}

fn find_command_in_path(cmd_name: &str, path_env: &OsStr) -> Option<PathBuf> {
    find_in_dirs(cmd_name, std::env::split_paths(path_env))
}

fn find_in_dirs(cmd_name: &str, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    if cmd_name.is_empty() {
        return None;
    }
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        #[cfg(windows)]
        {
            let has_ext = Path::new(cmd_name).extension().is_some();
            if has_ext {
                let p = dir.join(cmd_name);
                if p.is_file() {
                    return Some(p);
                }
            } else {
                for ext in ["exe", "cmd", "bat", "ps1", "com"] {
                    let p = dir.join(format!("{}.{}", cmd_name, ext));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let p = dir.join(cmd_name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn find_known_tool(first_token: &str) -> Option<(&'static CliToolSpec, &'static str)> {
    let lower = first_token.trim_matches(['"', '\'']).to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".ps1"))
        .unwrap_or(&lower);
    for spec in KNOWN_CLI_TOOLS {
        if let Some(matched) = spec.all_cmds().find(|c| *c == stem) {
            return Some((spec, matched));
        }
    }
    None
}

#[derive(Deserialize)]
pub struct CliToolsQuery {
    #[serde(default)]
    refresh: Option<String>,
}

pub async fn list_cli_tools(Query(q): Query<CliToolsQuery>) -> Json<Vec<CliToolStatus>> {
    let refresh = matches!(q.refresh.as_deref(), Some("1" | "true"));
    if refresh {
        invalidate_path_caches();
    } else if let Some((at, items)) = CLI_TOOLS_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if at.elapsed() < PATH_ENV_TTL {
            return Json(items.clone());
        }
    }
    let items = tokio::task::spawn_blocking(move || {
        let _guard = CLI_TOOLS_COMPUTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !refresh {
            if let Some((at, items)) = CLI_TOOLS_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                if at.elapsed() < PATH_ENV_TTL {
                    return items.clone();
                }
            }
        }
        let path_env = augmented_path_env();
        let computed = KNOWN_CLI_TOOLS
            .iter()
            .map(|spec| {
                let resolved = spec
                    .all_cmds()
                    .find_map(|c| find_command_in_path(c, &path_env).map(|p| (c, p)));
                let (cmd, path) = match resolved {
                    Some((c, p)) => (c, Some(p)),
                    None => (spec.cmd, None),
                };
                CliToolStatus {
                    id: spec.id.to_string(),
                    label: spec.label.to_string(),
                    cmd: cmd.to_string(),
                    installed: path.is_some(),
                    path: path.map(|p| p.to_string_lossy().to_string()),
                    install_hint: if cfg!(windows) {
                        spec.win_install.to_string()
                    } else {
                        spec.unix_install.to_string()
                    },
                }
            })
            .collect::<Vec<_>>();
        if !computed.is_empty() {
            *CLI_TOOLS_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), computed.clone()));
        }
        computed
    })
    .await
    .unwrap_or_default();

    Json(items)
}

#[cfg(windows)]
#[cfg(windows)]
fn build_windows_shell(
    shell_exe: &str,
    workspace: &Path,
    path_env: &OsStr,
    custom_cmd: Option<&str>,
    once: bool,
) -> CommandBuilder {
    let mut c = CommandBuilder::new(shell_exe);
    c.arg("-NoLogo");
    c.arg("-ExecutionPolicy");
    c.arg("Bypass");

    let utf8_init = "[Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [System.Text.UTF8Encoding]::new($false)";

    let wrapped = custom_cmd.map(crate::tasks::shell_command);
    if let Some(custom) = wrapped.as_deref().filter(|s| !s.is_empty()) {
        if !once {
            c.arg("-NoExit");
        }
        c.arg("-Command");
        // A `once` command runs on its own line (a trailing `#` comment cannot swallow what
        // follows) and the shell exits with the command's status.
        let run = if once {
            format!("\n{custom}\n$vireoOk = $?; if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; if (-not $vireoOk) {{ exit 1 }}\n")
        } else {
            custom.to_string()
        };
        let first_tok = custom.split_whitespace().next().unwrap_or("");
        if let Some((spec, matched_cmd)) = find_known_tool(first_tok) {
            let script = format!(
                "{utf8}; if (Get-Command '{exe}' -ErrorAction SilentlyContinue) {{ {cmd} }} else {{ Write-Host \"`n[Vireo] '{exe}' is not installed or not on PATH.\" -ForegroundColor Yellow; Write-Host \"Install with: {hint}\" -ForegroundColor Cyan; Write-Host \"After installing, click {label} above or run '{exe}' right here.`n\" -ForegroundColor DarkGray{missing} }}",
                utf8 = utf8_init,
                exe = matched_cmd,
                cmd = run,
                hint = spec.win_install,
                label = spec.label,
                missing = if once { "; exit 127" } else { "" },
            );
            c.arg(script);
        } else {
            c.arg(format!("{}; {}", utf8_init, run));
        }
    } else {
        c.arg("-NoExit");
        c.arg("-Command");
        c.arg(utf8_init);
    }

    c.cwd(workspace);
    c.env("PATH", path_env);
    c.env("VIREO_WORKSPACE", workspace);
    c.env("TERM", "xterm-256color");
    c.env("COLORTERM", "truecolor");
    c.env("FORCE_COLOR", "1");
    c.env("PYTHONUTF8", "1");
    c.env("PYTHONIOENCODING", "utf-8");
    c
}

#[cfg(not(windows))]
fn build_unix_shell(
    workspace: &Path,
    path_env: &OsStr,
    custom_cmd: Option<&str>,
    once: bool,
) -> CommandBuilder {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
    let mut c = CommandBuilder::new(&shell);
    if let Some(custom) = custom_cmd.map(str::trim).filter(|s| !s.is_empty()) {
        c.arg("-lc");
        // A `once` command ends the session with its own status; otherwise an interactive
        // login shell takes over when it finishes.
        let tail = if once {
            String::new()
        } else {
            format!("; exec \"{}\" -l", shell)
        };
        let first_tok = custom.split_whitespace().next().unwrap_or("");
        if let Some((spec, matched_cmd)) = find_known_tool(first_tok) {
            let script = format!(
                "if command -v {exe} >/dev/null 2>&1; then {cmd}; else printf '\\n\\033[33m[Vireo] '\\''{exe}'\\'' is not installed or not on PATH.\\033[0m\\n\\033[36mInstall with: {hint}\\033[0m\\n\\n'{missing}; fi{tail}",
                exe = matched_cmd,
                cmd = custom,
                hint = spec.unix_install,
                missing = if once { "; exit 127" } else { "" },
                tail = tail,
            );
            c.arg(script);
        } else if once {
            c.arg(custom);
        } else {
            c.arg(format!("{}{}", custom, tail));
        }
    }
    c.cwd(workspace);
    c.env("PATH", path_env);
    c.env("VIREO_WORKSPACE", workspace);
    c.env("TERM", "xterm-256color");
    c.env("COLORTERM", "truecolor");
    c.env("FORCE_COLOR", "1");
    c.env("PYTHONUTF8", "1");
    c.env("PYTHONIOENCODING", "utf-8");
    c
}

// ---------------------------------------------------------------------------
// Persistent PTY sessions
//
// A shell lives in a `PtySession` keyed by a client-chosen `sid`. WebSockets attach to and
// detach from it; the process only dies on an explicit kill, when it exits, or when it has
// been detached for `DETACHED_TTL`. Output is kept in a bounded ring so a re-attaching client
// can rebuild its screen, and delivery is flow-controlled with client ACKs.
// ---------------------------------------------------------------------------

/// How far into a new session's output ConPTY's startup cursor query is looked for.
const STARTUP_DSR_WINDOW: usize = 4096;

/// ConPTY (Windows console hosts) opens every session with a cursor-position query (`ESC[6n`)
/// and renders nothing until it is answered. Handles queries even when split across `read()`
/// boundaries so a prewarmed or replaying session can never hang blank waiting for a reply.
struct StartupDsrScanner {
    remaining: usize,
    pending: [u8; 3],
    pending_len: usize,
}

impl StartupDsrScanner {
    const DSR: &'static [u8] = b"\x1b[6n";

    fn new(enabled: bool) -> Self {
        Self {
            remaining: if enabled { STARTUP_DSR_WINDOW } else { 0 },
            pending: [0; 3],
            pending_len: 0,
        }
    }

    fn feed<'a>(&mut self, chunk: &'a [u8]) -> (Cow<'a, [u8]>, bool) {
        if self.remaining == 0 && self.pending_len == 0 {
            return (Cow::Borrowed(chunk), false);
        }
        let mut combined_owned;
        let buf: &[u8] = if self.pending_len == 0 {
            chunk
        } else {
            combined_owned = Vec::with_capacity(self.pending_len + chunk.len());
            combined_owned.extend_from_slice(&self.pending[..self.pending_len]);
            combined_owned.extend_from_slice(chunk);
            self.pending_len = 0;
            &combined_owned
        };

        if let Some(at) = buf.windows(Self::DSR.len()).position(|w| w == Self::DSR) {
            self.remaining = 0;
            let mut rest = Vec::with_capacity(buf.len() - Self::DSR.len());
            rest.extend_from_slice(&buf[..at]);
            rest.extend_from_slice(&buf[at + Self::DSR.len()..]);
            return (Cow::Owned(rest), true);
        }

        self.remaining = self.remaining.saturating_sub(chunk.len());
        // If we are still within the startup window, hold back a trailing 1–3 byte prefix of
        // `ESC[6n` so a split read still matches on the next chunk.
        if self.remaining > 0 {
            let max_prefix = buf.len().min(Self::DSR.len() - 1);
            for plen in (1..=max_prefix).rev() {
                if buf.ends_with(&Self::DSR[..plen]) {
                    self.pending[..plen].copy_from_slice(&buf[buf.len() - plen..]);
                    self.pending_len = plen;
                    let emit_len = buf.len() - plen;
                    return if combined_owned_active(buf, chunk) {
                        (Cow::Owned(buf[..emit_len].to_vec()), false)
                    } else {
                        (Cow::Borrowed(&chunk[..emit_len]), false)
                    };
                }
            }
        }

        if combined_owned_active(buf, chunk) {
            (Cow::Owned(buf.to_vec()), false)
        } else {
            (Cow::Borrowed(chunk), false)
        }
    }
}

#[inline]
fn combined_owned_active(buf: &[u8], chunk: &[u8]) -> bool {
    buf.as_ptr() != chunk.as_ptr() || buf.len() != chunk.len()
}

/// Terminal-generated mouse and focus reports are sent to the child before the client learns
/// the app switched them off (the output is still in flight), and an app that already left
/// mouse/focus mode reads them as typed text (`[<35;36;16M` appearing in a prompt). The reader
/// tracks the app's reporting modes from its output so such stragglers can be dropped.
#[derive(Default)]
struct ReportModes {
    /// Bits 0..=2: DECSET 1000/1002/1003 currently on. Bit 7: the app has toggled one at all.
    mouse: AtomicU8,
    /// Bit 0: DECSET 1004 on. Bit 7: the app has toggled it at all.
    focus: AtomicU8,
}

const MODES_SEEN: u8 = 0x80;

impl ReportModes {
    fn apply(&self, param: u32, on: bool) {
        let bit = match param {
            1000 => 1,
            1002 => 2,
            1003 => 4,
            1004 => {
                self.focus
                    .store(MODES_SEEN | u8::from(on), Ordering::Relaxed);
                return;
            }
            _ => return,
        };
        let cur = self.mouse.load(Ordering::Relaxed) & 0x07;
        let next = if on { cur | bit } else { cur & !bit };
        self.mouse.store(MODES_SEEN | next, Ordering::Relaxed);
    }

    /// Only once the app has explicitly switched a mode off: when nothing was ever seen
    /// (a console host that hides the sequences) every report passes through.
    fn mouse_blocked(&self) -> bool {
        self.mouse.load(Ordering::Relaxed) == MODES_SEEN
    }

    fn focus_blocked(&self) -> bool {
        self.focus.load(Ordering::Relaxed) == MODES_SEEN
    }
}

/// Follows `CSI ? Pm h/l` in the output stream, across chunk boundaries, with minimal copying.
#[derive(Default)]
struct ModeScanner {
    carry: Vec<u8>,
}

impl ModeScanner {
    const MAX_CARRY: usize = 40;

    fn feed(&mut self, chunk: &[u8], modes: &ReportModes) {
        let mut scan_from = 0usize;
        // Finish any incomplete `ESC[?...` carried from the previous read without copying `chunk`.
        if !self.carry.is_empty() {
            let take = chunk.len().min(Self::MAX_CARRY.saturating_sub(self.carry.len()));
            let mut stitched = [0u8; Self::MAX_CARRY];
            let carry_len = self.carry.len();
            stitched[..carry_len].copy_from_slice(&self.carry);
            stitched[carry_len..carry_len + take].copy_from_slice(&chunk[..take]);
            let total = carry_len + take;
            self.carry.clear();
            match Self::parse_at(&stitched[..total], modes) {
                ParseRes::Incomplete => {
                    if total < Self::MAX_CARRY {
                        self.carry.extend_from_slice(&stitched[..total]);
                        return;
                    }
                    // Overlong / malformed: resume scanning inside `chunk`.
                }
                ParseRes::Advance(consumed) => {
                    scan_from = consumed.saturating_sub(carry_len);
                }
            }
        }

        let mut i = scan_from;
        while let Some(rel) = chunk[i..].iter().position(|&b| b == 0x1b) {
            i += rel;
            match Self::parse_at(&chunk[i..], modes) {
                ParseRes::Incomplete => {
                    self.carry.extend_from_slice(&chunk[i..]);
                    return;
                }
                ParseRes::Advance(step) => {
                    i += step;
                }
            }
        }
    }

    fn parse_at(slice: &[u8], modes: &ReportModes) -> ParseRes {
        // `slice[0]` is 0x1b.
        let rest = &slice[1..];
        match rest {
            [] => ParseRes::Incomplete,
            [b'[', tail @ ..] => match tail {
                [] => ParseRes::Incomplete,
                [b'?', params @ ..] => {
                    match params
                        .iter()
                        .position(|b| !(b.is_ascii_digit() || *b == b';'))
                    {
                        Some(end) => {
                            if matches!(params[end], b'h' | b'l') {
                                let on = params[end] == b'h';
                                for p in params[..end].split(|b| *b == b';') {
                                    if let Some(n) = std::str::from_utf8(p)
                                        .ok()
                                        .and_then(|t| t.parse::<u32>().ok())
                                    {
                                        modes.apply(n, on);
                                    }
                                }
                            }
                            ParseRes::Advance(3 + end + 1)
                        }
                        None => {
                            if params.len() < 32 {
                                ParseRes::Incomplete
                            } else {
                                ParseRes::Advance(3 + params.len())
                            }
                        }
                    }
                }
                _ => ParseRes::Advance(2),
            },
            _ => ParseRes::Advance(1),
        }
    }
}

enum ParseRes {
    Incomplete,
    Advance(usize),
}

/// Length of a stale report starting at `data[i]` (where `data[i] == 0x1b`), if any.
#[inline]
fn stale_report_len(data: &[u8], i: usize, no_mouse: bool, no_focus: bool) -> Option<usize> {
    if data.get(i + 1) != Some(&b'[') {
        return None;
    }
    match data.get(i + 2) {
        Some(b'I' | b'O') if no_focus => Some(3),
        Some(b'<') if no_mouse => {
            let body = &data[i + 3..];
            let end = body
                .iter()
                .position(|b| !(b.is_ascii_digit() || *b == b';'))?;
            matches!(body[end], b'M' | b'm').then_some(3 + end + 1)
        }
        _ => None,
    }
}

/// Removes SGR mouse reports (`CSI < b;x;y M/m`) and focus reports (`CSI I`/`CSI O`) for the
/// modes the app has switched off. Returns `None` with zero allocation when nothing needs removing.
fn drop_stale_reports(data: &[u8], modes: &ReportModes) -> Option<Vec<u8>> {
    let (no_mouse, no_focus) = (modes.mouse_blocked(), modes.focus_blocked());
    if !(no_mouse || no_focus) {
        return None;
    }
    let mut scan = 0;
    let first_match = loop {
        let rel = data[scan..].iter().position(|&b| b == 0x1b)?;
        let idx = scan + rel;
        if let Some(len) = stale_report_len(data, idx, no_mouse, no_focus) {
            break (idx, len);
        }
        scan = idx + 1;
    };

    let mut out = Vec::with_capacity(data.len() - first_match.1);
    out.extend_from_slice(&data[..first_match.0]);
    let mut i = first_match.0 + first_match.1;
    while i < data.len() {
        if data[i] == 0x1b {
            if let Some(len) = stale_report_len(data, i, no_mouse, no_focus) {
                i += len;
                continue;
            }
        }
        out.push(data[i]);
        i += 1;
    }
    Some(out)
}

/// Set once app exit begins; no new shell is spawned after that.
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// How long a Unix shell gets to exit on SIGHUP before SIGKILL.
#[cfg(not(windows))]
const SHELL_EXIT_GRACE: Duration = Duration::from_millis(600);

enum PtyCmd {
    Resize(u16, u16),
    Kill,
    /// The child process ended (sent by its waiter thread).
    Exited,
}

struct Ring {
    data: VecDeque<u8>,
    /// Absolute stream offset of `data[0]`.
    base: u64,
}

impl Ring {
    fn end(&self) -> u64 {
        self.base + self.data.len() as u64
    }

    fn push(&mut self, bytes: &[u8]) {
        self.data.extend(bytes);
        if self.data.len() > REPLAY_CAP + REPLAY_SLACK {
            let drop = self.data.len() - REPLAY_CAP;
            // O(1) head advance in VecDeque (no 1 MiB memmove under the ring lock).
            self.data.drain(..drop);
            self.base += drop as u64;
            if self.data.capacity() > REPLAY_CAP + REPLAY_SLACK * 2 {
                self.data.shrink_to(REPLAY_CAP + REPLAY_SLACK * 2);
            }
        }
    }

    /// Up to `max` bytes starting at absolute offset `from` (clamped to what is still held).
    fn read(&self, from: u64, max: usize) -> (Vec<u8>, u64) {
        let from = from.max(self.base);
        let start = (from - self.base) as usize;
        if start >= self.data.len() {
            return (Vec::new(), from);
        }
        let take = max.min(self.data.len() - start);
        let mut out = Vec::with_capacity(take);
        let (a, b) = self.data.as_slices();
        if start < a.len() {
            let first = take.min(a.len() - start);
            out.extend_from_slice(&a[start..start + first]);
            let rem = take - first;
            if rem > 0 {
                out.extend_from_slice(&b[..rem]);
            }
        } else {
            let b_start = start - a.len();
            out.extend_from_slice(&b[b_start..b_start + take]);
        }
        (out, self.base + (start + take) as u64)
    }

    /// Where a new subscriber should start replaying. If the ring has wrapped, begin after
    /// the next newline so the replay does not open in the middle of an escape sequence.
    fn replay_start(&self) -> u64 {
        if self.base == 0 {
            return 0;
        }
        match self.data.iter().take(4096).position(|&b| b == b'\n') {
            Some(i) => self.base + i as u64 + 1,
            None => self.base,
        }
    }
}

struct ClientCursor {
    pos: AtomicU64,
    /// Monotonic ms since `PtySession::started_at` when this client last advanced/acked.
    last_active_ms: AtomicU64,
    /// Parked clients keep the session alive without throttling the PTY reader.
    parked: bool,
}

impl ClientCursor {
    fn touch(&self, now_ms: u64) {
        self.last_active_ms.store(now_ms, Ordering::Relaxed);
    }
}

struct PtySession {
    id: String,
    /// Dedicated stdin channel; dropped on teardown so a blocked writer can never stall `Kill`.
    input_tx: Mutex<Option<std_mpsc::SyncSender<Vec<u8>>>>,
    cmd_tx: std_mpsc::Sender<PtyCmd>,
    ring: Mutex<Ring>,
    /// Lock-free mirror of `ring.end()` for fast lag checks and coalescing decisions.
    ring_end: AtomicU64,
    /// Bumped (to the ring end) whenever output arrives or the process exits.
    updates: watch::Sender<u64>,
    started_at: Instant,
    /// Set immediately on kill/teardown so the reader stops throttling and drains ConPTY to EOF.
    killing: AtomicBool,
    exited: AtomicBool,
    /// Ends with its command (`PtyQuery::once`); kept in `finished` for replay after exit.
    once: bool,
    /// The process's exit code, once it has ended.
    exit_code: Mutex<Option<u32>>,
    /// Set by the control thread once the shell is gone and the PTY is closed.
    closed: Arc<AtomicBool>,
    /// Read cursor of every attached client (conn id -> cursor).
    cursors: Mutex<HashMap<u64, Arc<ClientCursor>>>,
    /// Wakes the PTY reader when a client ACKs or teardown starts (replaces 10 ms sleep polling).
    flow_wake: (Mutex<()>, Condvar),
    detached_since: Mutex<Option<Instant>>,
}

impl PtySession {
    fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn send(&self, cmd: PtyCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    fn send_input(&self, data: Vec<u8>) {
        if self.killing.load(Ordering::Acquire) || self.exited.load(Ordering::Acquire) {
            return;
        }
        let tx = self.input_tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(tx) = tx {
            // Non-blocking fallback avoids stalling Tokio workers if a hung shell's stdin pipe is full.
            let _ = tx.try_send(data);
        }
    }

    fn wake_reader(&self) {
        let _guard = self.flow_wake.0.lock().unwrap_or_else(|e| e.into_inner());
        self.flow_wake.1.notify_all();
    }

    fn kill(&self) {
        self.killing.store(true, Ordering::SeqCst);
        self.wake_reader();
        self.send(PtyCmd::Kill);
    }

    /// How far the slowest *actively ACKing* attached client trails the newest output.
    /// Parked or occluded clients (no ACK for > `CLIENT_ACTIVE_WINDOW_MS`) do not stall the child.
    fn active_slowest_lag(&self) -> u64 {
        let end = self.ring_end.load(Ordering::Acquire);
        let now = self.elapsed_ms();
        let cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
        cursors
            .values()
            .filter(|c| {
                !c.parked && now.saturating_sub(c.last_active_ms.load(Ordering::Relaxed)) <= CLIENT_ACTIVE_WINDOW_MS
            })
            .map(|c| end.saturating_sub(c.pos.load(Ordering::Relaxed)))
            .max()
            .unwrap_or(0)
    }
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<PtySession>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<PtySession>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Ends every live PTY session (e.g. on workspace switch) so old shells release their working
/// directory and memory immediately, without blocking future spawns.
pub fn close_all_sessions() {
    let all: Vec<Arc<PtySession>> = match sessions().lock() {
        Ok(mut map) => map.drain().map(|(_, s)| s).collect(),
        Err(_) => return,
    };
    if let Ok(mut done) = finished().lock() {
        done.clear();
    }
    for s in &all {
        s.kill();
    }
    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline && !all.iter().all(|s| s.closed.load(Ordering::Acquire)) {
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// App exit: ends every shell and waits (up to `timeout`) for each to close cleanly, so the
/// shells are not terminated mid-write when the process goes away.
pub fn shutdown_all(timeout: Duration) {
    // From here on nothing may start a shell: a process born while the app is exiting would be
    // torn down mid-startup.
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    let all: Vec<Arc<PtySession>> = match sessions().lock() {
        Ok(mut map) => map.drain().map(|(_, s)| s).collect(),
        Err(_) => return,
    };
    for s in &all {
        s.kill();
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !all.iter().all(|s| s.closed.load(Ordering::Acquire)) {
        std::thread::sleep(Duration::from_millis(15));
    }
}
/// `once` sessions that have ended, oldest first. A client re-attaching to one (terminal engine
/// switched, connection dropped) gets its final output and exit code instead of a re-run.
fn finished() -> &'static Mutex<Vec<Arc<PtySession>>> {
    static FINISHED: OnceLock<Mutex<Vec<Arc<PtySession>>>> = OnceLock::new();
    FINISHED.get_or_init(|| Mutex::new(Vec::new()))
}

fn finished_session(sid: &str) -> Option<Arc<PtySession>> {
    finished().lock().unwrap().iter().find(|s| s.id == sid).cloned()
}

/// Close-frame reason for an ended session: `exited` or `exited:<code>`.
fn exit_reason(session: &PtySession) -> String {
    match *session.exit_code.lock().unwrap() {
        Some(code) => format!("exited:{code}"),
        None => "exited".to_string(),
    }
}

fn remove_session(session: &Arc<PtySession>) {
    let mut map = sessions().lock().unwrap();
    if map.get(&session.id).is_some_and(|s| Arc::ptr_eq(s, session)) {
        map.remove(&session.id);
    }
}

fn ensure_reaper() {
    static START: Once = Once::new();
    START.call_once(|| {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let stale: Vec<Arc<PtySession>> = {
                    let mut map = sessions().lock().unwrap();
                    let mut ids: Vec<String> = map
                        .iter()
                        .filter(|(_, s)| {
                            s.cursors.lock().unwrap().is_empty()
                                && s.detached_since
                                    .lock()
                                    .unwrap()
                                    .is_some_and(|t| t.elapsed() > DETACHED_TTL)
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    // Also cap how many detached shells may linger (each pins a shell process
                    // and a replay buffer): drop the longest-detached beyond the cap.
                    let mut detached: Vec<(Instant, String)> = map
                        .iter()
                        .filter(|(id, s)| !ids.contains(id) && s.cursors.lock().unwrap().is_empty())
                        .filter_map(|(id, s)| {
                            s.detached_since.lock().unwrap().map(|t| (t, id.clone()))
                        })
                        .collect();
                    if detached.len() > MAX_DETACHED {
                        detached.sort();
                        let excess = detached.len() - MAX_DETACHED;
                        ids.extend(detached.into_iter().take(excess).map(|(_, id)| id));
                    }
                    ids.iter().filter_map(|id| map.remove(id)).collect()
                };
                for s in stale {
                    s.kill();
                }
            }
        });
    });
}

fn spawn_session(
    id: &str,
    cols: u16,
    rows: u16,
    workspace: &Path,
    custom_cmd: Option<&str>,
    extra: &SpawnExtra,
) -> Result<Arc<PtySession>, String> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("PTY error: {}", e))?;

    let path_env = augmented_path_env();

    #[cfg(windows)]
    let spawn_result = {
        let has_pwsh = find_command_in_path("pwsh.exe", &path_env).is_some();
        if has_pwsh {
            let mut pwsh_cmd = build_windows_shell("pwsh.exe", workspace, &path_env, custom_cmd, extra.once);
            extra.apply(&mut pwsh_cmd);
            match pair.slave.spawn_command(pwsh_cmd) {
                Ok(child) => Ok(child),
                Err(_) => {
                    let mut ps_cmd =
                        build_windows_shell("powershell.exe", workspace, &path_env, custom_cmd, extra.once);
                    extra.apply(&mut ps_cmd);
                    pair.slave.spawn_command(ps_cmd)
                }
            }
        } else {
            let mut ps_cmd = build_windows_shell("powershell.exe", workspace, &path_env, custom_cmd, extra.once);
            extra.apply(&mut ps_cmd);
            pair.slave.spawn_command(ps_cmd)
        }
    };

    #[cfg(not(windows))]
    let spawn_result = {
        let mut cmd = build_unix_shell(workspace, &path_env, custom_cmd, extra.once);
        extra.apply(&mut cmd);
        pair.slave.spawn_command(cmd)
    };

    let child = spawn_result.map_err(|e| format!("Failed to spawn shell: {}", e))?;
    drop(pair.slave);
    // The shell and everything it launches, so teardown can end them together.
    #[cfg(windows)]
    let tree = child.process_id().and_then(crate::jobobject::ProcessTree::adopt);

    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("PTY reader error: {}", e))?;
    let mut writer = pair
        .master
        .take_writer()
        .map_err(|e| format!("PTY writer error: {}", e))?;
    let master = pair.master;

    let (input_tx, input_rx) = std_mpsc::sync_channel::<Vec<u8>>(512);
    let (cmd_tx, cmd_rx) = std_mpsc::channel::<PtyCmd>();
    let report_modes = Arc::new(ReportModes::default());
    let (updates, _) = watch::channel(0u64);
    let session = Arc::new(PtySession {
        id: id.to_string(),
        input_tx: Mutex::new(Some(input_tx)),
        cmd_tx,
        ring: Mutex::new(Ring {
            data: VecDeque::new(),
            base: 0,
        }),
        ring_end: AtomicU64::new(0),
        updates,
        started_at: Instant::now(),
        killing: AtomicBool::new(false),
        exited: AtomicBool::new(false),
        once: extra.once,
        exit_code: Mutex::new(None),
        closed: Arc::new(AtomicBool::new(false)),
        cursors: Mutex::new(HashMap::new()),
        flow_wake: (Mutex::new(()), Condvar::new()),
        detached_since: Mutex::new(Some(Instant::now())),
    });

    // Dedicated stdin writer thread: decoupled from Resize/Kill so a blocked ConPTY stdin pipe
    // can never delay teardown or window resizing. Coalesces any queued keystrokes/pastes.
    {
        let report_modes = report_modes.clone();
        std::thread::spawn(move || {
            while let Ok(first) = input_rx.recv() {
                let mut batch = drop_stale_reports(&first, &report_modes).unwrap_or(first);
                while let Ok(more) = input_rx.try_recv() {
                    let filtered = drop_stale_reports(&more, &report_modes).unwrap_or(more);
                    batch.extend_from_slice(&filtered);
                    if batch.len() >= 16 * 1024 {
                        break;
                    }
                }
                if batch.is_empty() {
                    continue;
                }
                if writer.write_all(&batch).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
            drop(writer);
        });
    }

    // Reader: PTY -> ring. Gently throttles when an *active* client falls far behind, but
    // immediately bypasses throttling on teardown or if the client went idle/occluded so
    // background builds and `ClosePseudoConsole` never deadlock.
    {
        let session = session.clone();
        let report_modes = report_modes.clone();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 32 * 1024];
            let mut scanner = ModeScanner::default();
            let mut dsr = StartupDsrScanner::new(cfg!(windows));
            loop {
                while !session.killing.load(Ordering::Acquire)
                    && !session.exited.load(Ordering::Acquire)
                    && !SHUTTING_DOWN.load(Ordering::Acquire)
                    && session.active_slowest_lag() > FLOOD_LIMIT
                {
                    let guard = session.flow_wake.0.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = session
                        .flow_wake
                        .1
                        .wait_timeout(guard, Duration::from_millis(50));
                }
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let (chunk, answered_dsr) = dsr.feed(&buf[..n]);
                        if answered_dsr {
                            session.send_input(b"\x1b[1;1R".to_vec());
                        }
                        if chunk.is_empty() {
                            continue;
                        }
                        scanner.feed(&chunk, &report_modes);
                        let end = {
                            let mut ring = session.ring.lock().unwrap_or_else(|e| e.into_inner());
                            ring.push(&chunk);
                            ring.end()
                        };
                        session.ring_end.store(end, Ordering::Release);
                        session.updates.send_replace(end);
                    }
                }
            }
            // The output pipe can close just before the child is reaped (Unix): give the waiter
            // a moment so the close frame can report the exit code.
            if session.once {
                let deadline = Instant::now() + Duration::from_millis(500);
                while session.exit_code.lock().unwrap_or_else(|e| e.into_inner()).is_none()
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            // Kept for replay before `exited` is visible, so a client connecting meanwhile finds
            // either the live session or the finished one and never re-runs the command. A
            // session already dropped by `kill_pty` (tab closed / re-run) is not kept.
            let registered = sessions()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session.id)
                .is_some_and(|s| Arc::ptr_eq(s, &session));
            if session.once && registered {
                let mut done = finished().lock().unwrap_or_else(|e| e.into_inner());
                done.retain(|s| s.id != session.id);
                done.push(session.clone());
                let excess = done.len().saturating_sub(MAX_FINISHED);
                done.drain(..excess);
            }
            session.exited.store(true, Ordering::SeqCst);
            remove_session(&session);
            session.kill(); // make sure the control thread reaps the child
            let end = session.ring_end.load(Ordering::Acquire);
            session.updates.send_replace(end);
        });
    }

    // Waiter thread: blocks on child exit so control thread never polls `try_wait`.
    let mut killer = child.clone_killer();
    let child_done = Arc::new((Mutex::new(false), Condvar::new()));
    {
        let exit_tx = session.cmd_tx.clone();
        let done = child_done.clone();
        let mut child = child;
        let session = session.clone();
        std::thread::spawn(move || {
            let status = child.wait();
            *session.exit_code.lock().unwrap_or_else(|e| e.into_inner()) =
                status.ok().map(|s| s.exit_code());
            {
                let mut finished = done.0.lock().unwrap_or_else(|e| e.into_inner());
                *finished = true;
                done.1.notify_all();
            }
            let _ = exit_tx.send(PtyCmd::Exited);
        });
    }

    // Control thread: resize (coalesced), child-exit, and safe teardown.
    let closed = session.closed.clone();
    let ctrl_session = session.clone();
    std::thread::spawn(move || {
        let mut last_size = (cols, rows);
        let mut child_exited_naturally = false;
        loop {
            match cmd_rx.recv() {
                Ok(PtyCmd::Resize(mut c, mut r)) => {
                    // Drain any queued resizes so ConPTY only processes the latest dimensions.
                    let mut stop = false;
                    while let Ok(next) = cmd_rx.try_recv() {
                        match next {
                            PtyCmd::Resize(nc, nr) => {
                                c = nc;
                                r = nr;
                            }
                            PtyCmd::Exited => {
                                child_exited_naturally = true;
                                stop = true;
                                break;
                            }
                            PtyCmd::Kill => {
                                stop = true;
                                break;
                            }
                        }
                    }
                    if stop {
                        break;
                    }
                    let size = (c.max(10), r.max(4));
                    // Redundant resizes make ConPTY redraw the prompt; skip them.
                    if size != last_size {
                        last_size = size;
                        let _ = master.resize(PtySize {
                            rows: size.1,
                            cols: size.0,
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                }
                Ok(PtyCmd::Exited) => {
                    child_exited_naturally = true;
                    break;
                }
                Ok(PtyCmd::Kill) | Err(_) => break,
            }
        }

        // Unblock the reader unconditionally so ConPTY stdout drains to EOF during teardown,
        // and close stdin so the writer thread exits cleanly.
        ctrl_session.killing.store(true, Ordering::SeqCst);
        ctrl_session.wake_reader();
        if let Ok(mut tx) = ctrl_session.input_tx.lock() {
            *tx = None;
        }

        #[cfg(windows)]
        {
            if child_exited_naturally {
                // Let ConPTY flush the child's final output before closing the pseudoconsole.
                std::thread::sleep(Duration::from_millis(120));
            } else {
                // On Windows 11 (24H2/25H2), calling ClosePseudoConsole while pwsh.exe or a
                // spawned child is still running/initializing causes 0xC0000142 / "Unknown Hard
                // Error" as conhost.exe vanishes under live console clients. End the process tree
                // first while the console is alive, wait briefly for exit, then close ConPTY.
                if let Some(tree) = &tree {
                    tree.terminate();
                }
                let _ = killer.kill();
                let (lock, cvar) = &*child_done;
                let deadline = Instant::now() + Duration::from_millis(800);
                let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*done {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (g, _) = cvar.wait_timeout(done, rem).unwrap_or_else(|e| e.into_inner());
                    done = g;
                }
            }
            let (gone_tx, gone_rx) = std_mpsc::channel::<()>();
            std::thread::spawn(move || {
                drop(master);
                let _ = gone_tx.send(());
            });
            if gone_rx.recv_timeout(Duration::from_millis(1000)).is_err() {
                // Any lingering grandchild still holding the console: terminate the tree so
                // ClosePseudoConsole can finish cleanly.
                if let Some(tree) = &tree {
                    tree.terminate();
                }
                let _ = killer.kill();
                let _ = gone_rx.recv_timeout(Duration::from_millis(500));
            }
        }

        #[cfg(not(windows))]
        {
            if child_exited_naturally {
                std::thread::sleep(Duration::from_millis(50));
            }
            let (gone_tx, gone_rx) = std_mpsc::channel::<()>();
            std::thread::spawn(move || {
                drop(master);
                let _ = gone_tx.send(());
            });
            let (lock, cvar) = &*child_done;
            let deadline = Instant::now() + SHELL_EXIT_GRACE;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, _) = cvar.wait_timeout(done, rem).unwrap_or_else(|e| e.into_inner());
                done = g;
            }
            if !*done {
                let _ = killer.kill();
            }
            let _ = gone_rx.recv_timeout(Duration::from_millis(500));
        }

        closed.store(true, Ordering::Release);
    });

    Ok(session)
}

fn get_or_create(
    sid: &str,
    cols: u16,
    rows: u16,
    workspace: &Path,
    custom_cmd: Option<&str>,
    extra: &SpawnExtra,
) -> Result<Arc<PtySession>, String> {
    if let Some(existing) = sessions().lock().unwrap().get(sid) {
        if !existing.exited.load(Ordering::SeqCst) {
            return Ok(existing.clone());
        }
    }
    if extra.once {
        if let Some(done) = finished_session(sid) {
            return Ok(done);
        }
    }
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return Err("Vireo is shutting down".into());
    }
    let session = spawn_session(sid, cols, rows, workspace, custom_cmd, extra)?;
    let mut map = sessions().lock().unwrap();
    // Exit began while this shell was starting: `shutdown_all` already drained the map and will
    // never see it, so end it here.
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        session.kill();
        return Err("Vireo is shutting down".into());
    }
    if let Some(existing) = map.get(sid) {
        if !existing.exited.load(Ordering::SeqCst) {
            session.kill();
            return Ok(existing.clone());
        }
    }
    map.insert(sid.to_string(), session.clone());
    Ok(session)
}

/// Pre-spawns the default terminal tab's shell in the background so PowerShell / `$SHELL` boots
/// in parallel with WebView2 creation and is ready as soon as the UI connects.
pub fn prewarm_default_shell(workspace: PathBuf) {
    if workspace.as_os_str().is_empty() {
        return;
    }
    // The shell starts detached: if no client ever attaches, the reaper must still end it.
    ensure_reaper();
    std::thread::spawn(move || {
        let sid = format!("term::{}::shell-1::0::", workspace.to_string_lossy());
        let extra = SpawnExtra::default();
        let _ = get_or_create(&sid, 110, 28, &workspace, None, &extra);
    });
}

/// Registers an attached client's cursor and unregisters it on drop.
struct Attachment {
    session: Arc<PtySession>,
    conn_id: u64,
    cursor: Arc<ClientCursor>,
}

impl Attachment {
    fn new(session: Arc<PtySession>, start: u64, parked: bool) -> Self {
        static NEXT_CONN: AtomicU64 = AtomicU64::new(1);
        let conn_id = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
        let cursor = Arc::new(ClientCursor {
            pos: AtomicU64::new(start),
            last_active_ms: AtomicU64::new(session.elapsed_ms()),
            parked,
        });
        session
            .cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(conn_id, cursor.clone());
        *session.detached_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Self {
            session,
            conn_id,
            cursor,
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let mut cursors = self.session.cursors.lock().unwrap_or_else(|e| e.into_inner());
        cursors.remove(&self.conn_id);
        if cursors.is_empty() {
            *self
                .session
                .detached_since
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        drop(cursors);
        self.session.wake_reader();
    }
}

pub async fn ws_pty(
    ws: WebSocketUpgrade,
    Query(q): Query<PtyQuery>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_pty_socket(socket, q, state))
}

/// Explicitly end a session (tab closed, agent relaunched, workspace changed).
pub async fn kill_pty(Query(q): Query<KillQuery>) -> StatusCode {
    finished()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|s| s.id != q.sid);
    let session = sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&q.sid);
    if let Some(s) = session {
        s.kill();
    }
    StatusCode::NO_CONTENT
}

/// A parked client: counts as attached (so the shell is not reaped), never throttles the reader,
/// sends no output, and closes with 1000 when the shell exits. The client re-attaches normally
/// (with replay) when the tab is shown again.
async fn hold_parked(socket: WebSocket, sid: &str) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let session = sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(sid)
        .filter(|s| !s.exited.load(Ordering::SeqCst))
        .cloned();
    let Some(session) = session else {
        let _ = ws_tx
            .send(Message::Close(Some(CloseFrame { code: 1000, reason: "exited".into() })))
            .await;
        return;
    };
    let end = session.ring_end.load(Ordering::Acquire);
    let attachment = Attachment::new(session.clone(), end, true);
    let mut updates = session.updates.subscribe();
    let follow = async {
        loop {
            let exited = session.exited.load(Ordering::SeqCst);
            attachment
                .cursor
                .pos
                .store(session.ring_end.load(Ordering::Acquire), Ordering::Relaxed);
            if exited || updates.changed().await.is_err() {
                return true;
            }
        }
    };
    let client_gone = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Close(_) => break,
                Message::Text(txt) => {
                    if matches!(serde_json::from_str::<ClientPtyMsg>(&txt), Ok(ClientPtyMsg::Kill)) {
                        session.kill();
                    }
                }
                _ => {}
            }
        }
    };
    let exited = tokio::select! {
        e = follow => e,
        _ = client_gone => false,
    };
    drop(attachment);
    if exited {
        let _ = ws_tx
            .send(Message::Close(Some(CloseFrame { code: 1000, reason: "exited".into() })))
            .await;
    }
}

async fn handle_pty_socket(socket: WebSocket, q: PtyQuery, state: AppState) {
    static NEXT_ANON: AtomicUsize = AtomicUsize::new(1);
    ensure_reaper();
    if q.parked == Some(true) {
        if let Some(sid) = q.sid.as_deref().filter(|s| !s.is_empty()) {
            return hold_parked(socket, sid).await;
        }
    }

    let workspace = state.workspace_path().await;
    let cols = q.cols.unwrap_or(110).max(20);
    let rows = q.rows.unwrap_or(28).max(5);

    // Without a sid the shell is private to this socket and dies with it.
    let ephemeral = q.sid.as_deref().is_none_or(str::is_empty);
    let sid = match q.sid.clone().filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => format!("anon-{}", NEXT_ANON.fetch_add(1, Ordering::Relaxed)),
    };
    let custom_cmd = q.cmd.clone();
    let extra = SpawnExtra::from_query(&workspace, &q);

    let created = tokio::task::spawn_blocking({
        let sid = sid.clone();
        move || get_or_create(&sid, cols, rows, &workspace, custom_cmd.as_deref(), &extra)
    })
    .await;

    let session = match created {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let (mut tx, _) = socket.split();
            let _ = tx
                .send(Message::Text(format!("\r\n[{}]\r\n", e).into()))
                .await;
            // A clean close: a spawn failure must not look like a dropped backend and be retried.
            let _ = tx
                .send(Message::Close(Some(CloseFrame { code: 1000, reason: "exited:1".into() })))
                .await;
            return;
        }
        Err(_) => return,
    };

    let (replay_start, replay_end) = {
        let ring = session.ring.lock().unwrap_or_else(|e| e.into_inner());
        (ring.replay_start(), ring.end())
    };
    let attachment = Attachment::new(session.clone(), replay_start, false);
    let cursor = attachment.cursor.clone();
    let recv_cursor = attachment.cursor.clone();
    let mut updates = session.updates.subscribe();

    let acked = Arc::new(AtomicU64::new(0));
    let ack_notify = Arc::new(Notify::new());
    let (mut ws_tx, mut ws_rx) = socket.split();

    let mut send_task = {
        let session = session.clone();
        let acked = acked.clone();
        let ack_notify = ack_notify.clone();
        tokio::spawn(async move {
            let mut pos = replay_start;
            let mut sent_bytes: u64 = 0;
            let mut ready_sent = false;
            let mut last_send: Option<Instant> = None;
            loop {
                // Marks the end of the replay so the client can stop muting terminal replies.
                if !ready_sent && pos >= replay_end {
                    ready_sent = true;
                    if ws_tx
                        .send(Message::Text(r#"{"type":"ready"}"#.into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }

                // Flow control: wait for the client to catch up on what is already in flight.
                while sent_bytes.saturating_sub(acked.load(Ordering::Relaxed)) > ACK_WINDOW {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(250), ack_notify.notified())
                            .await;
                }

                // Wait until new bytes exist (or the session exited).
                let exited = session.exited.load(Ordering::SeqCst);
                let avail = session.ring_end.load(Ordering::Acquire).saturating_sub(pos);
                if avail == 0 {
                    if exited {
                        break;
                    }
                    if updates.changed().await.is_err() {
                        break;
                    }
                    continue;
                }

                // Burst coalescing for live output: if we were idle (e.g. user pressed a key),
                // flush immediately for 0 ms echo latency. Once a burst is active, wait up to
                // `COALESCE_WINDOW` (4 ms) so dozens of tiny ConPTY chunks collapse into one
                // binary WebSocket frame (preserving DEC 2026 sync frames and cutting lock/IPC
                // overhead dramatically).
                if ready_sent
                    && !exited
                    && avail < MAX_FRAME as u64
                    && last_send.is_some_and(|t| t.elapsed() < IDLE_FLUSH_THRESHOLD)
                {
                    let deadline = tokio::time::Instant::now() + COALESCE_WINDOW;
                    while !session.exited.load(Ordering::Acquire)
                        && session.ring_end.load(Ordering::Acquire).saturating_sub(pos)
                            < MAX_FRAME as u64
                    {
                        match tokio::time::timeout_at(deadline, updates.changed()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) | Err(_) => break,
                        }
                    }
                }

                let (chunk, next) = session
                    .ring
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .read(pos, MAX_FRAME);
                if chunk.is_empty() {
                    if session.exited.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                }

                // Output that wrapped out of the ring while we were stalled is simply skipped.
                sent_bytes += chunk.len() as u64;
                pos = next;
                cursor.pos.store(pos, Ordering::Relaxed);
                last_send = Some(Instant::now());
                if ws_tx.send(Message::Binary(chunk.into())).await.is_err() {
                    return;
                }
            }
            let _ = ws_tx
                .send(Message::Close(Some(CloseFrame {
                    code: 1000,
                    reason: exit_reason(&session).into(),
                })))
                .await;
        })
    };

    let mut recv_task = {
        let session = session.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_rx.next().await {
                match msg {
                    Message::Text(txt) => match serde_json::from_str::<ClientPtyMsg>(&txt) {
                        Ok(ClientPtyMsg::Input { data }) => {
                            session.send_input(data.into_bytes());
                        }
                        Ok(ClientPtyMsg::Resize { cols, rows }) => {
                            session.send(PtyCmd::Resize(cols, rows));
                        }
                        Ok(ClientPtyMsg::Ack { bytes }) => {
                            acked.fetch_max(bytes, Ordering::Relaxed);
                            recv_cursor.touch(session.elapsed_ms());
                            ack_notify.notify_one();
                            session.wake_reader();
                        }
                        Ok(ClientPtyMsg::Kill) => session.kill(),
                        Err(_) => session.send_input(txt.as_str().as_bytes().to_vec()),
                    },
                    Message::Binary(bytes) => session.send_input(bytes.to_vec()),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        })
    };

    tokio::select! {
        _ = &mut send_task => {
            recv_task.abort();
        },
        _ = &mut recv_task => {
            send_task.abort();
        },
    }

    drop(attachment);
    if ephemeral {
        remove_session(&session);
        session.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        drop_stale_reports, ModeScanner, ReportModes, Ring, StartupDsrScanner, REPLAY_CAP,
        REPLAY_SLACK,
    };
    use std::collections::VecDeque;

    /// A `once` session ends with its command, reports the exit code, and is kept for replay so
    /// re-attaching does not run the command again.
    #[test]
    fn once_session_ends_with_command_and_keeps_exit_code() {
        use super::{finished_session, get_or_create, sessions, SpawnExtra};
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir();
        let extra = SpawnExtra {
            once: true,
            ..SpawnExtra::default()
        };
        let sid = format!("test-once-{}", std::process::id());
        let s = get_or_create(&sid, 80, 24, &dir, Some("exit 3"), &extra).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !s.exited.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(s.exited.load(Ordering::SeqCst), "the shell should end with its command");
        assert_eq!(*s.exit_code.lock().unwrap(), Some(3));
        assert!(!sessions().lock().unwrap().contains_key(&sid));

        let again = get_or_create(&sid, 80, 24, &dir, Some("exit 3"), &extra).unwrap();
        assert!(std::sync::Arc::ptr_eq(&s, &again), "re-attach replays instead of re-running");
        assert!(finished_session(&sid).is_some());

        // A failing native command's status survives the wrapper script.
        let native = if cfg!(windows) { "cmd /c exit 5" } else { "sh -c 'exit 5'" };
        let sid2 = format!("{sid}-native");
        let s2 = get_or_create(&sid2, 80, 24, &dir, Some(native), &extra).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !s2.exited.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(*s2.exit_code.lock().unwrap(), Some(5));
    }

    #[test]
    fn strips_conpty_startup_query_including_split_chunks() {
        let mut sc = StartupDsrScanner::new(true);
        let (out, hit) = sc.feed(b"\x1b[?9001h\x1b[?1004h\x1b[6n");
        assert!(hit);
        assert_eq!(out.as_ref(), b"\x1b[?9001h\x1b[?1004h");

        // Split across two reads: `ESC[` at end of chunk 1, `6n` at start of chunk 2.
        let mut split = StartupDsrScanner::new(true);
        let (o1, h1) = split.feed(b"abc\x1b[");
        assert!(!h1);
        assert_eq!(o1.as_ref(), b"abc");
        let (o2, h2) = split.feed(b"6nxyz");
        assert!(h2);
        assert_eq!(o2.as_ref(), b"xyz");

        // Non-matching `ESC[` prefix is emitted intact on the next chunk.
        let mut nomatch = StartupDsrScanner::new(true);
        let (n1, mh1) = nomatch.feed(b"hi\x1b[");
        assert!(!mh1);
        assert_eq!(n1.as_ref(), b"hi");
        let (n2, mh2) = nomatch.feed(b"2J");
        assert!(!mh2);
        assert_eq!(n2.as_ref(), b"\x1b[2J");
    }

    #[test]
    fn ring_deque_wraps_and_reads_across_slices() {
        let mut r = Ring {
            data: VecDeque::new(),
            base: 0,
        };
        let block = vec![b'a'; 64 * 1024];
        for _ in 0..24 {
            r.push(&block);
        }
        assert!(r.base > 0);
        assert!(r.data.len() <= REPLAY_CAP + REPLAY_SLACK);
        let (chunk, next) = r.read(r.base, 128 * 1024);
        assert_eq!(chunk.len(), 128 * 1024);
        assert_eq!(next, r.base + 128 * 1024);
        assert!(chunk.iter().all(|&b| b == b'a'));
    }

    #[test]
    fn rapid_kill_tears_down_cleanly() {
        use super::{get_or_create, SpawnExtra};
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir();
        let extra = SpawnExtra::default();
        let sid = format!("test-kill-{}", std::process::id());
        let s = get_or_create(&sid, 80, 24, &dir, None, &extra).unwrap();
        // Kill immediately (exercises mid-startup ConPTY teardown path without hanging).
        s.kill();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !s.closed.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(s.closed.load(Ordering::Acquire), "session should close cleanly on rapid kill");
    }

    #[test]
    fn drops_reports_after_app_disables_modes() {
        let modes = ReportModes::default();
        let mut sc = ModeScanner::default();
        let report = b"a\x1b[<35;36;16M\x1b[Ob\x1b[A";
        assert!(drop_stale_reports(report, &modes).is_none(), "unknown state passes through");
        sc.feed(b"\x1b[?1003;1006h\x1b[?1004h", &modes);
        assert!(drop_stale_reports(report, &modes).is_none());
        sc.feed(b"x\x1b[?100", &modes);
        sc.feed(b"3l\x1b[?1004l", &modes);
        assert_eq!(drop_stale_reports(report, &modes).unwrap(), b"ab\x1b[A");
        // Plain arrow keys allocate nothing and pass through untouched.
        assert!(drop_stale_reports(b"\x1b[A\x1b[B", &modes).is_none());
    }
}
