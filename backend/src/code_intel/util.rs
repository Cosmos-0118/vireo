//! Process execution and workspace path resolution helpers.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static PATH_PROVIDER: OnceLock<fn() -> OsString> = OnceLock::new();
static MCP_MODE: AtomicBool = AtomicBool::new(false);

/// Mark this process as serving MCP (tighter output budget so hosts never spill to side files).
#[allow(dead_code)]
pub fn set_mcp_mode(on: bool) {
    MCP_MODE.store(on, Ordering::Relaxed);
}

pub(crate) fn is_mcp_mode() -> bool {
    MCP_MODE.load(Ordering::Relaxed)
}

thread_local! {
    /// Working budget of the current thread while a `run` script is calling `vx.*` (see [`with_output_budget`]).
    static BUDGET_OVERRIDE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with [`output_budget`] raised (or lowered) to `bytes` on this thread; the previous value is
/// restored afterwards, even if `f` panics. Scripts use it so intermediate results can be large
/// while only the script's final value is capped to the caller's real budget.
#[allow(dead_code)] // only the `vx` bin's `run` calls it; the app shares this module
pub fn with_output_budget<T>(bytes: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUDGET_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(BUDGET_OVERRIDE.with(|c| c.replace(Some(bytes))));
    f()
}

/// True inside [`with_output_budget`]: a script is reading, so `view` may return more than one screen.
pub(crate) fn in_script_budget() -> bool {
    BUDGET_OVERRIDE.with(|c| c.get()).is_some()
}

/// Unified byte budget across view, outline, search, map, ast, check, xref, git, and explore.
/// MCP hosts spill outputs to side files around 10-12 KB, so MCP caps at 9,500 bytes while CLI
/// allows 16,000 bytes. `VX_MAX_BYTES` overrides either; a script's working budget overrides all.
pub(crate) fn output_budget() -> usize {
    if let Some(n) = BUDGET_OVERRIDE.with(|c| c.get()) {
        return n;
    }
    if let Ok(v) = std::env::var("VX_MAX_BYTES") {
        if let Ok(n) = v.trim().parse::<usize>() {
            return n.clamp(2_000, 64_000);
        }
    }
    if is_mcp_mode() { 9_500 } else { 16_000 }
}

/// Source of the PATH used when spawning helper tools (rg, ast-grep, build commands). Optional;
/// the provider is expected to cache. Only the main app calls this; the `vx` bin includes this
/// module but never calls it.
#[allow(dead_code)]
pub fn set_path_provider(f: fn() -> OsString) {
    let _ = PATH_PROVIDER.set(f);
}

fn path_env() -> Option<OsString> {
    PATH_PROVIDER.get().map(|f| f())
}

/// Third-party tools shipped next to the executable by the installer / portable ZIP
/// (`tools/git/cmd` for MinGit, `tools/bin` for rg and gh); only the ones present.
fn bundled_tool_dirs() -> Vec<PathBuf> {
    let Some(root) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("tools"))) else {
        return Vec::new();
    };
    [root.join("git").join("cmd"), root.join("bin")].into_iter().filter(|d| d.is_dir()).collect()
}

/// Append the bundled tool directories to this process's PATH so every child process (git, rg,
/// gh, terminals, agent CLIs) can find them. They go last: a copy the user installed keeps
/// precedence, along with its config and credential setup. Call first thing in `main`, before
/// any other thread starts.
pub fn use_bundled_tools() {
    let dirs = bundled_tool_dirs();
    if dirs.is_empty() {
        return;
    }
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut all: Vec<PathBuf> = std::env::split_paths(&current).collect();
    let same = |a: &Path, b: &Path| {
        let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
        norm(a) == norm(b)
    };
    let mut changed = false;
    for d in dirs {
        if !all.iter().any(|e| same(e, &d)) {
            all.push(d);
            changed = true;
        }
    }
    if changed {
        if let Ok(joined) = std::env::join_paths(all) {
            std::env::set_var("PATH", joined);
        }
    }
}

#[cfg(windows)]
static RESOLVE_CACHE: Mutex<Option<std::collections::HashMap<String, (Instant, OsString)>>> = Mutex::new(None);

/// Windows: `Command::new("foo")` only tries `foo.exe`, so npm/scoop shims (`foo.cmd`, `foo.bat`)
/// look "not installed". Resolve extension-less names against PATH ourselves.
#[cfg(windows)]
fn resolve_program(program: &str) -> OsString {
    let p = Path::new(program);
    if p.extension().is_some() || p.components().count() > 1 {
        return program.into();
    }
    if let Some((at, hit)) = RESOLVE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(program))
    {
        if at.elapsed() < Duration::from_secs(60) {
            return hit.clone();
        }
    }
    let path = path_env().or_else(|| std::env::var_os("PATH")).unwrap_or_default();
    let mut found: OsString = program.into();
    'outer: for dir in std::env::split_paths(&path) {
        for ext in ["exe", "cmd", "bat"] {
            let cand = dir.join(format!("{program}.{ext}"));
            if cand.is_file() {
                found = cand.into_os_string();
                break 'outer;
            }
        }
    }
    RESOLVE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .insert(program.to_string(), (Instant::now(), found.clone()));
    found
}

pub(crate) fn command(program: &str) -> Command {
    #[cfg(windows)]
    let mut c = Command::new(resolve_program(program));
    #[cfg(not(windows))]
    let mut c = Command::new(program);
    if let Some(p) = path_env() {
        c.env("PATH", p);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

pub(crate) struct RunOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub secs: f64,
}

fn pump<R: Read + Send + 'static>(mut r: R, buf: Arc<Mutex<Vec<u8>>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = r.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if let Ok(mut b) = buf.lock() {
                if b.len() < 2 * 1024 * 1024 {
                    b.extend_from_slice(&chunk[..n]);
                }
            }
        }
    })
}

/// Output buffers shared with a running child's reader threads, so a caller can peek at progress.
#[derive(Clone, Default)]
pub(crate) struct Capture {
    pub out: Arc<Mutex<Vec<u8>>>,
    pub err: Arc<Mutex<Vec<u8>>>,
    /// Set to end the child early (its result is no longer wanted).
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl Capture {
    /// Last non-empty line of stderr, else stdout (cargo prints `Compiling x (n/m)` to stderr).
    pub fn last_line(&self) -> Option<String> {
        let tail = |b: &Arc<Mutex<Vec<u8>>>| -> Option<String> {
            let g = b.lock().ok()?;
            let from = g.len().saturating_sub(4096);
            String::from_utf8_lossy(&g[from..])
                .split(['\n', '\r'])
                .map(|l| l.trim())
                .rev()
                .find(|l| !l.is_empty())
                .map(str::to_string)
        };
        tail(&self.err).or_else(|| tail(&self.out))
    }
}

/// Kill a child and everything it spawned. On Windows `Child::kill` only ends the direct child
/// (the shell wrapper), leaving cargo/rustc/test binaries running and holding pipes and locks.
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let _ = command("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn run_capture(cmd: Command, timeout: Duration) -> Result<RunOut, String> {
    run_capture_into(cmd, timeout, Capture::default())
}

pub(crate) fn run_capture_into(mut cmd: Command, timeout: Duration, cap: Capture) -> Result<RunOut, String> {
    let start = Instant::now();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let (out_buf, err_buf, cancel) = (cap.out, cap.err, cap.cancel);
    let t1 = child.stdout.take().map(|s| pump(s, out_buf.clone()));
    let t2 = child.stderr.take().map(|s| pump(s, err_buf.clone()));
    let mut timed_out = false;
    let mut wait_ms = 1u64;
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if start.elapsed() >= timeout || cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    timed_out = true;
                    kill_tree(&mut child);
                    break -1;
                }
                // Short jobs (rg, git) finish in a few ms: back off from 1ms up to 40ms.
                std::thread::sleep(Duration::from_millis(wait_ms));
                wait_ms = (wait_ms * 2).min(40);
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    if !timed_out {
        for t in [t1, t2].into_iter().flatten() {
            let _ = t.join();
        }
    }
    let take = |b: &Arc<Mutex<Vec<u8>>>| {
        String::from_utf8_lossy(&b.lock().map(|g| g.clone()).unwrap_or_default()).to_string()
    };
    Ok(RunOut {
        code,
        stdout: take(&out_buf),
        stderr: take(&err_buf),
        timed_out,
        secs: start.elapsed().as_secs_f64(),
    })
}

/// Split a command line into argv when it needs no shell at all (no operators, expansion or
/// escapes). Anything a shell would interpret returns `None`, so quoting stays the shell's job.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn split_simple_command(cmd: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = cmd.trim().chars().collect();
    let mut args: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut has_tok = false;
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some('\'') => {
                if c == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        return None; // `''` escape: leave to the shell
                    }
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            Some(_) => match c {
                '"' => quote = None,
                '$' | '`' | '\n' | '\r' => return None,
                '\\' if chars.get(i + 1) == Some(&'"') => return None,
                _ => cur.push(c),
            },
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    has_tok = true;
                }
                c if c.is_whitespace() => {
                    if has_tok {
                        args.push(std::mem::take(&mut cur));
                        has_tok = false;
                    }
                }
                '|' | '&' | ';' | '<' | '>' | '(' | ')' | '{' | '}' | '$' | '`' | '*' | '?' | '%' | '~' | '@' | '#'
                | '!' | ',' => return None,
                _ => {
                    cur.push(c);
                    has_tok = true;
                }
            },
        }
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    if has_tok {
        args.push(cur);
    }
    (!args.is_empty()).then_some(args)
}

/// Windows PowerShell 5.1 has no `&&` / `||`. Rewrites a pure top-level `A && B && C` (or `||`)
/// chain into statements it runs the same way; anything else is returned unchanged.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn rewrite_chain_operators(cmd: &str) -> String {
    let chars: Vec<char> = cmd.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut ops: Vec<&str> = Vec::new();
    let (mut cur, mut quote, mut depth, mut i) = (String::new(), None::<char>, 0i32, 0usize);
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' | '{' | '[' => depth += 1,
            ')' | '}' | ']' => depth -= 1,
            '&' | '|' if depth == 0 && chars.get(i + 1) == Some(&c) => {
                ops.push(if c == '&' { "&&" } else { "||" });
                parts.push(std::mem::take(&mut cur));
                i += 2;
                continue;
            }
            _ => {}
        }
        cur.push(c);
        i += 1;
    }
    if ops.is_empty() || quote.is_some() || ops.iter().any(|o| *o != ops[0]) || cmd.contains(';') {
        return cmd.to_string();
    }
    parts.push(cur);
    let guard = if ops[0] == "&&" { "$?" } else { "-not $?" };
    let mut out = parts[0].trim().to_string();
    for p in &parts[1..] {
        out.push_str(&format!("; if ({guard}) {{ {} }}", p.trim()));
    }
    out
}

#[cfg(windows)]
fn installed_program(name: &str) -> Option<PathBuf> {
    let r = PathBuf::from(resolve_program(name));
    r.is_file().then_some(r)
}

/// Build the process for a `check`-style command line. Windows: a plain command (`cargo test -p x`)
/// runs directly, so quoting survives and the child is the real program (killable as one);
/// otherwise PowerShell 7 (`pwsh`) when installed, else Windows PowerShell 5.1 with `&&` / `||`
/// chains rewritten.
pub(crate) fn shell_command(cmd: &str) -> Command {
    let c = shell_command_raw(cmd);
    #[cfg(windows)]
    let c = with_msvc(c, cmd);
    c
}

/// Windows: `vcvars64.bat` of the newest Visual Studio install. `VX_VCVARS` (full path) overrides.
#[cfg(windows)]
fn find_vcvars64() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VX_VCVARS").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    let rel = ["VC", "Auxiliary", "Build", "vcvars64.bat"];
    let roots: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|p| PathBuf::from(p).join("Microsoft Visual Studio"))
        .filter(|p| p.is_dir())
        .collect();
    // Scan <root>/<year or major>/<edition>/VC/Auxiliary/Build. Majors below 100 (18 = VS 2026) are
    // newer than any year-named folder (2022), so rank them above.
    let mut found: Vec<(u32, PathBuf)> = Vec::new();
    for root in &roots {
        for ver in std::fs::read_dir(root).into_iter().flatten().flatten() {
            let n: u32 = ver.file_name().to_string_lossy().parse().unwrap_or(0);
            for ed in std::fs::read_dir(ver.path()).into_iter().flatten().flatten() {
                let bat = rel.iter().fold(ed.path(), |p, s| p.join(s));
                if bat.is_file() {
                    found.push((if n < 100 { n + 3000 } else { n }, bat));
                }
            }
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    found.into_iter().next().map(|(_, p)| p)
}

/// Windows: the C++ build environment (`vcvars64.bat`) as the variables that differ from this
/// process's, or `None` when `cl.exe` is already on PATH, no Visual Studio is found, or loading
/// it failed. Loaded once per process (it takes a second or two).
#[cfg(windows)]
fn msvc_env() -> Option<&'static Vec<(String, String)>> {
    static ENV: OnceLock<Option<Vec<(String, String)>>> = OnceLock::new();
    ENV.get_or_init(|| {
        if installed_program("cl").is_some() {
            return None;
        }
        use std::os::windows::process::CommandExt;
        let bat = find_vcvars64()?;
        let mut c = Command::new("cmd.exe");
        c.raw_arg(format!("/d /s /c \"call \"{}\" >nul 2>&1 && set\"", bat.display()));
        c.creation_flags(0x0800_0000);
        let out = run_capture(c, Duration::from_secs(60)).ok().filter(|o| o.code == 0)?;
        let vars: Vec<(String, String)> = out
            .stdout
            .lines()
            .filter_map(|l| l.split_once('='))
            .filter(|(k, _)| !k.is_empty() && !k.starts_with('='))
            .filter(|(k, v)| std::env::var_os(k).is_none_or(|cur| cur.to_string_lossy() != *v))
            .map(|(k, v)| (k.to_string(), v.trim_end().to_string()))
            .collect();
        (!vars.is_empty()).then_some(vars)
    })
    .as_ref()
}

/// Windows: give Rust/C++/.NET build commands the Visual Studio environment when it isn't already
/// loaded, so `cargo` finds `cl.exe`/`link.exe` without a Developer shell.
#[cfg(windows)]
fn with_msvc(mut c: Command, cmd: &str) -> Command {
    let l = cmd.to_ascii_lowercase();
    if !["cargo", "rustc", "cmake", "msbuild", "tauri"].iter().any(|k| l.contains(k)) {
        return c;
    }
    let Some(vars) = msvc_env() else { return c };
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    for (k, v) in vars {
        if k.eq_ignore_ascii_case("PATH") {
            // Keep whatever PATH the command already has (the app's), and add only what VS brings.
            let base = c
                .get_envs()
                .find(|(n, _)| n.to_string_lossy().eq_ignore_ascii_case("PATH"))
                .and_then(|(_, val)| val.map(|x| x.to_os_string()))
                .or_else(|| std::env::var_os("PATH"))
                .unwrap_or_default();
            let have: std::collections::HashSet<String> = std::env::split_paths(&base).map(|d| norm(&d)).collect();
            let mut dirs: Vec<PathBuf> = std::env::split_paths(v).filter(|d| !have.contains(&norm(d))).collect();
            dirs.extend(std::env::split_paths(&base));
            if let Ok(joined) = std::env::join_paths(dirs) {
                c.env("PATH", joined);
            }
        } else {
            c.env(k, v);
        }
    }
    c
}

fn shell_command_raw(cmd: &str) -> Command {
    #[cfg(windows)]
    {
        if let Some(argv) = split_simple_command(cmd) {
            let head = &argv[0];
            if !head.contains(['/', '\\', ':']) {
                if let Some(exe) = installed_program(head).filter(|p| {
                    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                }) {
                    let mut c = command(&exe.to_string_lossy());
                    c.args(&argv[1..]);
                    return c;
                }
            }
        }
        if installed_program("pwsh").is_some() {
            let mut c = command("pwsh.exe");
            c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", cmd]);
            return c;
        }
        let mut c = command("powershell.exe");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &rewrite_chain_operators(cmd)]);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = command("sh");
        c.args(["-lc", cmd]);
        c
    }
}

// ---------------------------------------------------------------------------------------------
// Paths & smart monorepo resolution
// ---------------------------------------------------------------------------------------------

pub(crate) fn norm_slashes(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    s.strip_prefix("//?/").unwrap_or(&s).trim_end_matches('/').to_string()
}

pub(crate) fn ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | "dist" | "build" | ".next" | ".nuxt" | "__pycache__"
            | ".venv" | "venv" | ".turbo" | ".cache" | "coverage" | "obj" | ".gradle" | ".vs" | ".idea"
    )
}

/// Resolve a workspace-relative path (or an absolute path inside the workspace).
pub fn resolve(ws: &Path, p: &str) -> Result<PathBuf, String> {
    let cleaned = p.trim().trim_matches('"').trim_matches('\'').replace('\\', "/");
    if cleaned.is_empty() {
        return Err("empty path".into());
    }
    let pb = Path::new(&cleaned);
    if pb.is_absolute() {
        let ws_s = norm_slashes(ws);
        let p_s = norm_slashes(pb);
        if p_s.eq_ignore_ascii_case(&ws_s) {
            return Ok(ws.to_path_buf());
        }
        if let Some(head) = p_s.get(..ws_s.len()) {
            if head.eq_ignore_ascii_case(&ws_s) && p_s.as_bytes().get(ws_s.len()) == Some(&b'/') {
                return resolve(ws, &p_s[ws_s.len() + 1..]);
            }
        }
        return Err(format!("path is outside the workspace: {p} (vx workspace: {ws_s})"));
    }
    let mut out = ws.to_path_buf();
    for comp in pb.components() {
        match comp {
            std::path::Component::Normal(c) => out.push(c),
            std::path::Component::CurDir => {}
            _ => return Err("path traversal is not allowed".into()),
        }
    }
    Ok(out)
}

pub(crate) fn rel_of(ws: &Path, full: &Path) -> String {
    let w = norm_slashes(ws);
    let f = norm_slashes(full);
    if f.eq_ignore_ascii_case(&w) {
        return ".".to_string();
    }
    if f.len() > w.len() && f[..w.len()].eq_ignore_ascii_case(&w) && f.as_bytes()[w.len()] == b'/' {
        return f[w.len() + 1..].to_string();
    }
    f
}

/// Resolve a path trying `cwd` first (when inside `ws`), then `ws`.
pub(crate) fn resolve_with_cwd(ws: &Path, cwd: Option<&Path>, p: &str) -> Result<PathBuf, String> {
    let cleaned = p.trim().trim_matches('"').trim_matches('\'').replace('\\', "/");
    if cleaned.is_empty() {
        return Err("empty path".into());
    }
    if Path::new(&cleaned).is_absolute() {
        return resolve(ws, &cleaned);
    }
    if let Some(c) = cwd {
        if let Ok(from_cwd) = resolve(ws, &c.join(&cleaned).to_string_lossy()) {
            if from_cwd.exists() {
                return Ok(from_cwd);
            }
        }
    }
    resolve(ws, &cleaned)
}

/// Top-level non-ignored directories inside the workspace (e.g. `["backend/", "frontend/"]`).
pub(crate) fn top_level_dirs(ws: &Path) -> Vec<String> {
    let mut dirs: Vec<String> = std::fs::read_dir(ws)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.') && !ignored_dir(n))
        .map(|n| format!("{n}/"))
        .collect();
    dirs.sort();
    dirs
}

/// No-op hook retained for callers that mutate directory structure.
pub(crate) fn invalidate_entries_cache() {}

/// Workspace-relative `(path, is_dir)` entries (gitignore-aware, capped). Deliberately uncached:
/// writes resolve through this and must immediately see any file created externally (ambiguity checks).
fn workspace_entries(ws: &Path) -> Vec<(String, bool)> {
    let walk = ignore::WalkBuilder::new(ws)
        .hidden(true)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            e.depth() == 0 || !(e.file_type().is_some_and(|t| t.is_dir()) && ignored_dir(&name))
        })
        .build();
    let mut list = Vec::new();
    for e in walk.flatten() {
        if e.depth() == 0 {
            continue;
        }
        if list.len() >= 6000 {
            break;
        }
        let Some(t) = e.file_type() else { continue };
        if t.is_dir() || t.is_file() {
            list.push((rel_of(ws, e.path()), t.is_dir()));
        }
    }
    list
}

/// Find workspace-relative files and/or directories matching `raw` by path suffix (e.g.
/// `src/components/BranchBar.tsx` -> `frontend/src/components/BranchBar.tsx`) or basename.
pub(crate) fn find_path_candidates(
    ws: &Path,
    raw: &str,
    want_files: bool,
    want_dirs: bool,
) -> Vec<String> {
    let mut q = raw.trim().trim_matches('"').trim_matches('\'').replace('\\', "/");
    while let Some(rest) = q.strip_prefix("./") {
        q = rest.to_string();
    }
    let q = q.trim_end_matches('/');
    if q.is_empty() {
        return Vec::new();
    }
    let q_low = q.to_lowercase();
    let suffix = format!("/{q_low}");
    let has_slash = q_low.contains('/');
    let mut exact_suffix = Vec::new();
    let mut basename_hits = Vec::new();
    for (rel, is_dir) in workspace_entries(ws) {
        if (is_dir && !want_dirs) || (!is_dir && !want_files) {
            continue;
        }
        let rel_low = rel.to_lowercase();
        if rel_low == q_low || rel_low.ends_with(&suffix) {
            exact_suffix.push(rel);
        } else if !has_slash && rel_low.rsplit('/').next() == Some(q_low.as_str()) {
            basename_hits.push(rel);
        }
    }
    let mut out = if !exact_suffix.is_empty() { exact_suffix } else { basename_hits };
    out.sort();
    out.dedup();
    out
}
/// Prefix an op's output with a `(resolved ...)` path note, when there is one.
pub(crate) fn with_note(note: Option<String>, out: String) -> String {
    match note {
        Some(n) => format!("{n}\n{out}"),
        None => out,
    }
}


/// Resolve an existing file (or dir) for any operation, read or write: the exact path (cwd, then
/// workspace root) wins; otherwise a single unambiguous suffix/basename match in the workspace is
/// used and a one-line `(resolved ...)` note is returned. Ambiguous or unknown paths are errors that
/// list the candidates, so a write never lands on a guess.
pub(crate) fn resolve_existing(
    ws: &Path,
    cwd: Option<&Path>,
    p: &str,
    want_files: bool,
    want_dirs: bool,
) -> Result<(PathBuf, Option<String>), String> {
    let full = resolve_with_cwd(ws, cwd, p)?;
    let kind_ok = |f: &Path| (want_files && f.is_file()) || (want_dirs && f.is_dir());
    if kind_ok(&full) {
        return Ok((full, None));
    }
    let typed = rel_of(ws, &full);
    if full.is_dir() && !want_dirs {
        return Err(format!("{typed} is a directory (list it with: vx map --dir {typed})"));
    }
    let cands = find_path_candidates(ws, &typed, want_files, want_dirs);
    if cands.len() == 1 {
        let hit = resolve(ws, &cands[0])?;
        return Ok((hit, Some(format!("(resolved `{typed}` -> `{}`)", cands[0]))));
    }
    Err(missing_path_err(ws, &typed, want_files, want_dirs))
}

/// Where a new file should go. Prefers a location whose parent folder already exists (cwd, then
/// workspace root, then a unique suffix match of the parent folder, e.g. `components/ui/X.tsx` ->
/// `frontend/src/components/ui/X.tsx`), so a monorepo-relative path doesn't silently create a
/// parallel tree at the root. Falls back to the workspace-relative path (parents are created).
pub(crate) fn resolve_new_file(ws: &Path, cwd: Option<&Path>, p: &str) -> Result<(PathBuf, Option<String>), String> {
    let cleaned = p.trim().trim_matches('"').trim_matches('\'').replace('\\', "/");
    let from_ws = resolve(ws, &cleaned)?;
    if Path::new(&cleaned).is_absolute() {
        return Ok((from_ws, None));
    }
    if let Some(c) = cwd {
        if let Ok(from_cwd) = resolve(ws, &c.join(&cleaned).to_string_lossy()) {
            if from_cwd.exists() || from_cwd.parent().is_some_and(Path::is_dir) {
                return Ok((from_cwd, None));
            }
        }
    }
    if from_ws.exists() || from_ws.parent().is_some_and(Path::is_dir) {
        return Ok((from_ws, None));
    }
    if let Some((parent, name)) = cleaned.trim_end_matches('/').rsplit_once('/') {
        let cands = find_path_candidates(ws, parent, false, true);
        if cands.len() == 1 {
            let rel = format!("{}/{name}", cands[0]);
            return Ok((resolve(ws, &rel)?, Some(format!("(resolved `{cleaned}` -> `{rel}`)"))));
        }
    }
    Ok((from_ws, None))
}

/// Format an actionable "not found" error with candidate matches or top-level workspace dirs.
pub(crate) fn missing_path_err(ws: &Path, display: &str, want_files: bool, want_dirs: bool) -> String {
    let cands = find_path_candidates(ws, display, want_files, want_dirs);
    if !cands.is_empty() {
        let shown: Vec<&str> = cands.iter().take(6).map(String::as_str).collect();
        let more = if cands.len() > 6 { format!(" (+{} more)", cands.len() - 6) } else { String::new() };
        return format!("{display} not found. Did you mean: {}{more}?", shown.join(", "));
    }
    let tops = top_level_dirs(ws);
    if !tops.is_empty() {
        format!("{display} not found (workspace root dirs: {})", tops.join(", "))
    } else {
        format!("{display} not found")
    }
}

// ---------------------------------------------------------------------------------------------
// Fair output budgets
// ---------------------------------------------------------------------------------------------

/// Max-min fair ("water-filling") split of `total` bytes over items of the given natural `lens`.
/// Every item at or under the fair share keeps its full length; what they leave unused is shared
/// equally by the larger ones, whatever their order. Each item is also guaranteed at least
/// `min(total / n, min_floor)` (or its whole length when shorter), so an early large item can never
/// starve a later one. The result sums to at most `total`.
pub(crate) fn water_fill_budgets(lens: &[usize], total: usize, min_floor: usize) -> Vec<usize> {
    let n = lens.len();
    if n == 0 {
        return Vec::new();
    }
    let floor = (total / n).min(min_floor);
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| lens[i]);
    let mut alloc = vec![0usize; n];
    let mut remaining = total;
    for (pos, &i) in order.iter().enumerate() {
        let left = n - pos;
        let share = remaining / left;
        if lens[i] <= share {
            alloc[i] = lens[i];
            remaining -= lens[i];
        } else {
            // Everything from here on is larger than the fair share: split what is left evenly.
            let extra = remaining % left;
            for (k, &j) in order[pos..].iter().enumerate() {
                alloc[j] = (share + usize::from(k < extra)).min(lens[j]);
            }
            break;
        }
    }
    for (a, &len) in alloc.iter_mut().zip(lens) {
        *a = (*a).max(floor.min(len));
    }
    alloc
}

/// Cut `body` to about `max` bytes at a line boundary. Returns the kept text plus
/// `(shown_lines, total_lines)` when something was dropped.
pub(crate) fn clip_lines(body: &str, max: usize) -> (String, Option<(usize, usize)>) {
    if body.len() <= max {
        return (body.to_string(), None);
    }
    let total = body.lines().count();
    let mut out = String::new();
    let mut shown = 0usize;
    for line in body.lines() {
        if out.len() + line.len() + 1 > max {
            break;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    (out, Some((shown, total)))
}

/// Fair assembly of `(header, body)` sections under `total` bytes (see [`water_fill_budgets`]):
/// every section keeps all it needs up to its fair share and none is dropped. A section that is
/// still too long is clipped at a line boundary and followed by `notice(index, shown, total_lines)`.
/// Returns the text and the indices of the clipped sections.
pub(crate) fn assemble_fair(
    parts: &[(String, String)],
    total: usize,
    notice: &dyn Fn(usize, usize, usize) -> String,
) -> (String, Vec<usize>) {
    let lens: Vec<usize> = parts.iter().map(|(h, b)| h.len() + b.len() + 1).collect();
    let mut allocs = water_fill_budgets(&lens, total, 600);
    let n_cut = (0..parts.len()).filter(|&i| lens[i] > allocs[i]).count();
    if n_cut > 0 {
        // Leave room for the per-section notices and the caller's one-line summary.
        allocs = water_fill_budgets(&lens, total.saturating_sub(120 * n_cut + 160), 600);
    }
    let mut out = String::new();
    let mut clipped = Vec::new();
    for (i, (header, body)) in parts.iter().enumerate() {
        out.push_str(header);
        let avail = allocs[i].saturating_sub(header.len());
        if lens[i] <= allocs[i] {
            out.push_str(body);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }
        let (kept, info) = clip_lines(body, avail);
        out.push_str(&kept);
        if let Some((shown, all)) = info {
            out.push_str(&notice(i, shown, all));
            clipped.push(i);
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    (out, clipped)
}

/// True when a section's own text already says it was cut short (`…[N more …]` style markers).
pub(crate) fn looks_truncated(body: &str) -> bool {
    body.lines().any(|l| l.starts_with("…["))
}

// ---------------------------------------------------------------------------------------------
// Read-only access outside the workspace
// ---------------------------------------------------------------------------------------------

static EXTRA_READ_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Allow read-only `search` / `view` under `raw` (the CLI's `--allow-dir`). Env vars and `~` expand.
#[allow(dead_code)]
pub fn add_read_dir(raw: &str) -> Result<(), String> {
    let expanded = expand_user_path(raw);
    let p = std::fs::canonicalize(&expanded).map_err(|e| format!("--allow-dir `{raw}`: {e}"))?;
    let p = strip_verbatim(p);
    let mut g = EXTRA_READ_DIRS.lock().unwrap_or_else(|e| e.into_inner());
    if !g.contains(&p) {
        g.push(p);
    }
    Ok(())
}

/// Directories that read-only tools may enter besides the workspace: `VX_READ_DIRS` (a PATH-style
/// list) plus any `--allow-dir`.
pub(crate) fn read_dirs() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = EXTRA_READ_DIRS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(v) = std::env::var_os("VX_READ_DIRS") {
        for d in std::env::split_paths(&v).filter(|d| !d.as_os_str().is_empty()) {
            let d = std::fs::canonicalize(&d).map(strip_verbatim).unwrap_or(d);
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p,
    }
}

/// Expand a leading `~`, `$VAR` / `${VAR}` and (Windows) `%VAR%` in a user-supplied path.
/// Unknown variables are left as typed.
pub(crate) fn expand_user_path(raw: &str) -> String {
    let s = raw.trim().trim_matches('"').trim_matches('\'');
    if !s.contains(['$', '%']) && !s.starts_with('~') {
        return s.to_string();
    }
    let mut out = String::new();
    let mut rest = s;
    if let Some(tail) = s.strip_prefix('~') {
        if tail.is_empty() || tail.starts_with(['/', '\\']) {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
            if let Some(h) = home {
                out.push_str(&h.to_string_lossy());
                rest = tail;
            }
        }
    }
    let cs: Vec<char> = rest.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        let var_end = |from: usize, close: char| cs[from..].iter().position(|&x| x == close).map(|p| from + p);
        let sub = |name: &str| std::env::var(name).ok().filter(|_| !name.is_empty());
        if c == '$' && cs.get(i + 1) == Some(&'{') {
            if let Some(end) = var_end(i + 2, '}') {
                let name: String = cs[i + 2..end].iter().collect();
                if let Some(v) = sub(&name) {
                    out.push_str(&v);
                    i = end + 1;
                    continue;
                }
            }
        } else if c == '$' {
            let mut end = i + 1;
            while end < cs.len() && (cs[end].is_ascii_alphanumeric() || cs[end] == '_') {
                end += 1;
            }
            let name: String = cs[i + 1..end].iter().collect();
            if let Some(v) = sub(&name) {
                out.push_str(&v);
                i = end;
                continue;
            }
        } else if c == '%' && cfg!(windows) {
            if let Some(end) = var_end(i + 1, '%') {
                let name: String = cs[i + 1..end].iter().collect();
                if let Some(v) = sub(&name) {
                    out.push_str(&v);
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Case-insensitive "is `p` equal to or under `root`" on slash-normalized paths.
pub(crate) fn path_within(root: &Path, p: &Path) -> bool {
    let (r, f) = (norm_slashes(root), norm_slashes(p));
    f.eq_ignore_ascii_case(&r)
        || (f.len() > r.len() && f.is_char_boundary(r.len()) && f[..r.len()].eq_ignore_ascii_case(&r) && f.as_bytes()[r.len()] == b'/')
}

/// Read-only external path resolution. `Ok(None)`: not an external path (relative, or inside the
/// workspace), so the normal workspace-bound resolution applies. `Ok(Some(path))`: an existing
/// absolute path outside the workspace that this call may read (`allow_outside`, or inside a
/// `VX_READ_DIRS` / `--allow-dir` directory). Otherwise an actionable error. Relative `..` paths are
/// never handled here: they keep failing in [`resolve`].
pub(crate) fn external_read_target(ws: &Path, raw: &str, allow_outside: bool) -> Result<Option<PathBuf>, String> {
    let expanded = expand_user_path(raw).replace('\\', "/");
    if expanded.is_empty() || !Path::new(&expanded).is_absolute() {
        return Ok(None);
    }
    // Reject traversal components even in absolute spellings.
    if Path::new(&expanded).components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err("path traversal is not allowed".into());
    }
    let p = Path::new(&expanded);
    if path_within(ws, p) {
        return Ok(None);
    }
    let outside = || {
        format!(
            "path `{raw}` is outside the workspace (`{}`); pass `allow_outside: true` (or set `VX_READ_DIRS` / `--allow-dir`) for read-only access",
            norm_slashes(ws)
        )
    };
    let Ok(canon) = std::fs::canonicalize(p).map(strip_verbatim) else {
        let dirs = read_dirs();
        return if allow_outside || dirs.iter().any(|d| path_within(d, p)) {
            Err(format!("path `{raw}` not found"))
        } else {
            Err(outside())
        };
    };
    if path_within(ws, &canon) {
        return Ok(None);
    }
    if allow_outside || read_dirs().iter().any(|d| path_within(d, &canon)) {
        Ok(Some(canon))
    } else {
        Err(outside())
    }
}

/// The one-line note that marks output read from outside the workspace.
pub(crate) fn external_note(p: &Path) -> String {
    format!("(external read-only: {})", norm_slashes(p))
}

pub(crate) fn is_external_note(n: &str) -> bool {
    n.starts_with("(external read-only:")
}
