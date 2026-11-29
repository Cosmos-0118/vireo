//! Agent usage for the status bar, read from the session logs the CLIs already write
//! (`~/.claude/projects/<workspace>/*.jsonl`, `~/.codex/sessions/YYYY/MM/DD/*.jsonl`).
//! That covers agents run in the terminal as well as in the chat panel, with no extra wiring.
//!
//! Claude's real plan limits (5-hour session and weekly %) are not in the logs. When Claude Code
//! is signed in with a subscription, they are read from the same OAuth usage endpoint Claude
//! Code's own `/usage` screen uses, with the access token Claude Code stored. The token is only
//! read, never refreshed (refreshing would rotate it under Claude Code's feet); when it has
//! expired the bar falls back to log totals until Claude Code refreshes it on its next run.

use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::state::AppState;

const BLOCK_SECS: u64 = 5 * 3600;
const DAY_SECS: u64 = 24 * 3600;
const CACHE_TTL: Duration = Duration::from_secs(10);
/// Plan limits move slowly; poll the endpoint at most this often.
const QUOTA_TTL: Duration = Duration::from_secs(60);
/// After a failure (offline, 429, 5xx), wait longer before trying again.
const QUOTA_RETRY: Duration = Duration::from_secs(300);
const QUOTA_URL: &str = "https://api.anthropic.com/api/oauth/usage";

#[derive(Clone, Serialize, Default)]
pub struct ClaudeUsage {
    /// Tokens (input + output + cache writes) in the current 5-hour block, all projects.
    pub block_tokens: u64,
    /// When the current block ends (unix seconds); 0 when no block is active.
    pub block_resets_at: u64,
    /// Tokens used by this workspace in the last 24 hours.
    pub day_tokens: u64,
    /// Share of this workspace's input tokens (last 24h) served from the prompt cache, 0..1.
    pub cache_hit: f64,
    /// Tokens held in the latest conversation's context, and its window size.
    pub ctx_tokens: u64,
    pub ctx_window: u64,
    /// When that conversation last changed (unix seconds); 0 when there is none.
    pub ctx_updated_at: u64,
    pub model: String,
    /// Plan limits from the OAuth usage endpoint; None when unavailable (see `quota_status`).
    pub quota: Option<ClaudeQuota>,
    /// "ok", "no_credentials" (API key / not signed in), "expired" or "error".
    pub quota_status: &'static str,
    /// Subscription type Claude Code recorded at sign-in ("pro", "max", ...), if any.
    pub plan: String,
}

#[derive(Clone, Serialize, Default, Debug, PartialEq)]
pub struct QuotaWindow {
    /// 0..100
    pub used_percent: f64,
    /// Unix seconds; 0 when the window has not started.
    pub resets_at: u64,
}

#[derive(Clone, Serialize, Default, Debug, PartialEq)]
pub struct ClaudeQuota {
    pub five_hour: Option<QuotaWindow>,
    pub seven_day: Option<QuotaWindow>,
    pub seven_day_opus: Option<QuotaWindow>,
    pub seven_day_sonnet: Option<QuotaWindow>,
}

#[derive(Clone, Serialize, Default)]
pub struct RateWindow {
    pub used_percent: f64,
    pub window_minutes: u64,
    pub resets_at: u64,
}

#[derive(Clone, Serialize, Default)]
pub struct CodexUsage {
    pub day_tokens: u64,
    pub ctx_tokens: u64,
    pub ctx_window: u64,
    pub primary: Option<RateWindow>,
    pub secondary: Option<RateWindow>,
}

#[derive(Clone, Serialize, Default)]
pub struct UsageRes {
    pub claude: Option<ClaudeUsage>,
    pub codex: Option<CodexUsage>,
}

static CACHE: Mutex<Option<(Instant, PathBuf, UsageRes)>> = Mutex::new(None);

#[derive(Clone)]
struct QuotaRead {
    quota: Option<ClaudeQuota>,
    status: &'static str,
    plan: String,
}

/// Last endpoint reading and when to ask again.
static QUOTA: Mutex<Option<(Instant, QuotaRead)>> = Mutex::new(None);

pub async fn get_usage(State(state): State<AppState>) -> Json<UsageRes> {
    let ws = state.workspace_path().await;
    if let Some((at, p, res)) = CACHE.lock().ok().and_then(|g| g.clone()) {
        if p == ws && at.elapsed() < CACHE_TTL {
            return Json(res);
        }
    }
    let quota = claude_quota(state.http_client()).await;
    let ws2 = ws.clone();
    let mut res = tokio::task::spawn_blocking(move || collect(&ws2)).await.unwrap_or_default();
    if res.claude.is_none() && quota.quota.is_some() {
        // Signed in with fresh limits but no recent local logs: still worth showing.
        res.claude = Some(ClaudeUsage { ctx_window: 200_000, ..Default::default() });
    }
    if let Some(c) = res.claude.as_mut() {
        c.quota = quota.quota;
        c.quota_status = quota.status;
        c.plan = quota.plan;
    }
    if let Ok(mut g) = CACHE.lock() {
        *g = Some((Instant::now(), ws, res.clone()));
    }
    Json(res)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from)
}

/// Claude Code's config dir (`CLAUDE_CONFIG_DIR` overrides `~/.claude`).
fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".claude")))
}

async fn claude_quota(client: &reqwest::Client) -> QuotaRead {
    if let Some((next, read)) = QUOTA.lock().ok().and_then(|g| g.clone()) {
        if Instant::now() < next {
            return read;
        }
    }
    let read = fetch_quota(client).await;
    let ttl = if read.status == "error" { QUOTA_RETRY } else { QUOTA_TTL };
    if let Ok(mut g) = QUOTA.lock() {
        *g = Some((Instant::now() + ttl, read.clone()));
    }
    read
}

async fn fetch_quota(client: &reqwest::Client) -> QuotaRead {
    let none = |status| QuotaRead { quota: None, status, plan: String::new() };
    // macOS keeps these in the Keychain instead; reading it would prompt, so only the file is used.
    let Some(path) = claude_config_dir().map(|d| d.join(".credentials.json")) else {
        return none("no_credentials");
    };
    let Ok(text) = tokio::fs::read_to_string(&path).await else { return none("no_credentials") };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return none("no_credentials") };
    let Some(oauth) = v.get("claudeAiOauth") else { return none("no_credentials") };
    let plan = oauth.get("subscriptionType").and_then(Value::as_str).unwrap_or("").to_string();
    let Some(token) = oauth.get("accessToken").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
        return none("no_credentials");
    };
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let expires_ms = oauth.get("expiresAt").and_then(Value::as_u64).unwrap_or(u64::MAX);
    if expires_ms <= now_ms {
        return QuotaRead { quota: None, status: "expired", plan };
    }
    let resp = client
        .get(QUOTA_URL)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header(reqwest::header::USER_AGENT, concat!("vireo/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(8))
        .send()
        .await;
    let body = match resp {
        Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
        Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
            return QuotaRead { quota: None, status: "expired", plan };
        }
        _ => None,
    };
    match body.as_ref().and_then(parse_quota) {
        Some(q) => QuotaRead { quota: Some(q), status: "ok", plan },
        None => QuotaRead { quota: None, status: "error", plan },
    }
}

/// `{ five_hour: { utilization, resets_at }, seven_day: {...}, seven_day_opus, seven_day_sonnet }`
fn parse_quota(v: &Value) -> Option<ClaudeQuota> {
    let win = |k: &str| {
        let w = v.get(k).filter(|w| w.is_object())?;
        let used_percent = w.get("utilization").and_then(Value::as_f64)?;
        let resets_at = match w.get("resets_at") {
            Some(Value::String(s)) => parse_iso(s).unwrap_or(0),
            Some(n) => n.as_u64().unwrap_or(0),
            None => 0,
        };
        Some(QuotaWindow { used_percent: used_percent.clamp(0.0, 100.0), resets_at })
    };
    let q = ClaudeQuota {
        five_hour: win("five_hour"),
        seven_day: win("seven_day"),
        seven_day_opus: win("seven_day_opus"),
        seven_day_sonnet: win("seven_day_sonnet"),
    };
    (q.five_hour.is_some() || q.seven_day.is_some()).then_some(q)
}

fn collect(ws: &Path) -> UsageRes {
    let Some(home) = home_dir() else {
        return UsageRes::default();
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let claude_root = claude_config_dir().unwrap_or_else(|| home.join(".claude")).join("projects");
    UsageRes {
        claude: claude_usage(&claude_root, ws, now),
        codex: codex_usage(&home.join(".codex").join("sessions"), ws, now),
    }
}

/// Files under `dir` (one level of subfolders when `nested`) modified within `max_age` seconds.
fn recent_jsonl(dir: &Path, now: u64, max_age: u64) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0u8)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() {
                if depth < 4 {
                    stack.push((p, depth + 1));
                }
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                let m = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if now.saturating_sub(m) <= max_age {
                    out.push((p, m));
                }
            }
        }
    }
    out
}

/// Claude Code stores a workspace under its path with every non-alphanumeric char as `-`.
fn claude_dir_name(ws: &Path) -> String {
    ws.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[derive(Clone, Copy)]
struct Msg {
    ts: u64,
    /// input + output + cache writes
    billed: u64,
    /// In this workspace.
    mine: bool,
    /// All prompt tokens (fresh + cache reads + cache writes).
    input: u64,
    cache_read: u64,
}

// Session logs are append-only and grow to hundreds of MB, so each file is parsed once and later
// polls read only its new tail. `offset` stops after the last complete line: a line still being
// written is read whole next time.

/// What one Claude transcript has contributed so far.
#[derive(Default)]
struct ClaudeFile {
    offset: u64,
    /// Messages with an id; streamed turns log the same id repeatedly and the last one wins.
    by_id: HashMap<String, Msg>,
    anon: Vec<Msg>,
    /// Latest main-thread (timestamp, ctx tokens, model).
    last_ctx: Option<(u64, u64, String)>,
    /// Largest main-thread context seen; above 200k proves a 1M window.
    max_ctx: u64,
}

/// What one Codex rollout has contributed so far.
#[derive(Default)]
struct CodexFile {
    offset: u64,
    /// Working directory from `session_meta` (compared at read time: the workspace can change).
    cwd: Option<String>,
    total: u64,
    ctx: Option<(u64, u64)>,
    limits: Option<(Option<RateWindow>, Option<RateWindow>)>,
}

type FileCache<T> = Mutex<Option<HashMap<PathBuf, T>>>;
static CLAUDE_FILES: FileCache<ClaudeFile> = Mutex::new(None);
static CODEX_FILES: FileCache<CodexFile> = Mutex::new(None);

fn lock_files<T>(m: &'static FileCache<T>) -> MutexGuard<'static, Option<HashMap<PathBuf, T>>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Brings one cached file up to date: a file that shrank (rewritten) is parsed again from the
/// start, an unchanged one is not opened.
fn refresh<T: Default>(st: &mut T, offset: fn(&mut T) -> &mut u64, path: &Path, mut on_line: impl FnMut(&mut T, &[u8])) {
    let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else { return };
    if len < *offset(st) {
        *st = T::default();
    }
    if len == *offset(st) {
        return;
    }
    let mut pos = *offset(st);
    read_lines_from(path, &mut pos, |line| on_line(st, line));
    *offset(st) = pos;
}

/// Feeds each complete line after `*pos` to `f`, advancing `pos` past it.
fn read_lines_from(path: &Path, pos: &mut u64, mut f: impl FnMut(&[u8])) {
    let Ok(file) = std::fs::File::open(path) else { return };
    let mut r = BufReader::with_capacity(64 * 1024, file);
    if r.seek(SeekFrom::Start(*pos)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(n) if n > 0 && buf.last() == Some(&b'\n') => {
                *pos += n as u64;
                f(&buf);
            }
            _ => break,
        }
        // Don't hold on to a buffer sized for one huge tool-output line.
        if buf.capacity() > 1 << 20 {
            buf = Vec::new();
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Drops cached files that fell out of the scan window.
fn prune<T>(cache: &mut HashMap<PathBuf, T>, live: &HashSet<PathBuf>) {
    cache.retain(|p, _| live.contains(p));
}

// Typed views of the few fields read: the parser skips everything else (message content, tool
// output) without building it.
#[derive(Deserialize)]
struct ClaudeLine<'a> {
    #[serde(borrow, default)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(rename = "isSidechain", default)]
    is_sidechain: Option<bool>,
    #[serde(borrow, default)]
    message: Option<ClaudeMessage<'a>>,
}

#[derive(Deserialize)]
struct ClaudeMessage<'a> {
    #[serde(borrow, default)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    model: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<ClaudeTokens>,
}

#[derive(Deserialize)]
struct ClaudeTokens {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
}

fn claude_line(st: &mut ClaudeFile, line: &[u8]) {
    if !contains(line, b"\"usage\"") {
        return;
    }
    let Ok(v) = serde_json::from_slice::<ClaudeLine>(line) else { return };
    let Some(msg) = v.message else { return };
    let Some(u) = msg.usage else { return };
    let model = msg.model.as_deref().unwrap_or("");
    if model == "<synthetic>" {
        return;
    }
    let n = |x: Option<u64>| x.unwrap_or(0);
    let ts = v.timestamp.as_deref().and_then(parse_iso).unwrap_or(0);
    let billed = n(u.input_tokens) + n(u.output_tokens) + n(u.cache_creation_input_tokens);
    let ctx = n(u.input_tokens) + n(u.cache_read_input_tokens) + n(u.cache_creation_input_tokens);
    let m = Msg { ts, billed, mine: false, input: ctx, cache_read: n(u.cache_read_input_tokens) };
    match msg.id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => {
            st.by_id.insert(id.to_string(), m);
        }
        None => st.anon.push(m),
    }
    if v.is_sidechain != Some(true) {
        st.max_ctx = st.max_ctx.max(ctx);
        st.last_ctx = Some((ts, ctx, model.to_string()));
    }
}

#[derive(Deserialize)]
struct CodexLine<'a> {
    #[serde(borrow, default)]
    payload: Option<CodexPayload<'a>>,
}

#[derive(Deserialize)]
struct CodexPayload<'a> {
    #[serde(borrow, default)]
    cwd: Option<Cow<'a, str>>,
    #[serde(default)]
    info: Option<CodexInfo>,
    #[serde(default)]
    rate_limits: Option<CodexLimits>,
}

#[derive(Deserialize)]
struct CodexInfo {
    #[serde(default)]
    total_token_usage: Option<CodexTotal>,
    #[serde(default)]
    last_token_usage: Option<CodexTotal>,
    #[serde(default)]
    model_context_window: Option<u64>,
}

#[derive(Deserialize)]
struct CodexTotal {
    #[serde(default)]
    total_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CodexLimits {
    #[serde(default)]
    primary: Option<CodexWindow>,
    #[serde(default)]
    secondary: Option<CodexWindow>,
}

#[derive(Deserialize)]
struct CodexWindow {
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    window_minutes: Option<u64>,
    #[serde(default)]
    resets_at: Option<u64>,
}

impl From<CodexWindow> for RateWindow {
    fn from(w: CodexWindow) -> Self {
        RateWindow {
            used_percent: w.used_percent.unwrap_or(0.0),
            window_minutes: w.window_minutes.unwrap_or(0),
            resets_at: w.resets_at.unwrap_or(0),
        }
    }
}

fn codex_line(st: &mut CodexFile, line: &[u8]) {
    if contains(line, b"\"session_meta\"") {
        if let Ok(v) = serde_json::from_slice::<CodexLine>(line) {
            st.cwd = v.payload.and_then(|p| p.cwd).map(Cow::into_owned);
        }
        return;
    }
    if !contains(line, b"\"token_count\"") {
        return;
    }
    let Ok(v) = serde_json::from_slice::<CodexLine>(line) else { return };
    let Some(p) = v.payload else { return };
    if let Some(info) = p.info {
        st.total = info.total_token_usage.and_then(|t| t.total_tokens).unwrap_or(st.total);
        if let Some(last) = info.last_token_usage.and_then(|t| t.total_tokens) {
            st.ctx = Some((last, info.model_context_window.unwrap_or(0)));
        }
    }
    if let Some(r) = p.rate_limits {
        st.limits = Some((r.primary.map(Into::into), r.secondary.map(Into::into)));
    }
}
/// The `model` Claude Code is configured with (`opus[1m]`, ...): project local, project, then user
/// settings. Transcripts log the bare model id, so the 1M variant is only visible here.
fn configured_model(root: &Path, ws: &Path) -> String {
    let mut files = vec![
        ws.join(".claude").join("settings.local.json"),
        ws.join(".claude").join("settings.json"),
    ];
    if let Some(cfg) = root.parent() {
        files.push(cfg.join("settings.json"));
    }
    files
        .iter()
        .filter_map(|p| std::fs::read(p).ok())
        .filter_map(|b| serde_json::from_slice::<Value>(&b).ok())
        .find_map(|v| v.get("model").and_then(Value::as_str).map(str::to_lowercase))
        .unwrap_or_default()
}

/// Context window of the latest conversation. A logged `[1m]` id, a context already past 200k, or
/// a configured `[1m]` model of the same family prove 1M; otherwise it is the standard 200k.
fn ctx_window_for(model: &str, configured: &str, max_ctx: u64) -> u64 {
    let model = model.to_lowercase();
    let family = ["opus", "sonnet", "haiku", "fable"].into_iter().find(|f| model.contains(f));
    let configured_1m = configured.contains("[1m]") && family.is_none_or(|f| configured.contains(f));
    if model.contains("[1m]") || configured_1m || max_ctx > 200_000 { 1_000_000 } else { 200_000 }
}

fn claude_usage(root: &Path, ws: &Path, now: u64) -> Option<ClaudeUsage> {
    if !root.is_dir() {
        return None;
    }
    let mine = claude_dir_name(ws).to_lowercase();
    // One entry per distinct assistant message.
    let mut msgs: Vec<Msg> = Vec::new();
    let mut latest_ctx: Option<(u64, u64, String)> = None; // (last message time, ctx tokens, model)
    let mut max_ctx = 0u64;
    let Ok(projects) = std::fs::read_dir(root) else { return None };
    let mut guard = lock_files(&CLAUDE_FILES);
    let cache = guard.get_or_insert_with(HashMap::new);
    let mut live = HashSet::new();
    for proj in projects.flatten() {
        let is_mine = proj.file_name().to_string_lossy().to_lowercase() == mine;
        for (file, mtime) in recent_jsonl(&proj.path(), now, DAY_SECS) {
            let st = cache.entry(file.clone()).or_default();
            refresh(st, |s| &mut s.offset, &file, claude_line);
            let tag = |m: &Msg| Msg { mine: is_mine, ..*m };
            msgs.extend(st.by_id.values().map(tag));
            msgs.extend(st.anon.iter().map(tag));
            if is_mine {
                max_ctx = max_ctx.max(st.max_ctx);
                if let Some((ts, ctx, model)) = &st.last_ctx {
                    // The message's own time, not the file's mtime: other log lines bump that.
                    let at = if *ts > 0 { *ts } else { mtime };
                    if latest_ctx.as_ref().is_none_or(|(m, _, _)| at > *m) {
                        latest_ctx = Some((at, *ctx, model.clone()));
                    }
                }
            }
            live.insert(file);
        }
    }
    prune(cache, &live);
    drop(guard);
    if msgs.is_empty() {
        return None;
    }
    msgs.sort_by_key(|m| m.ts);
    // 5-hour blocks: a block opens at the hour of its first message and lasts five hours.
    let mut block_start = 0u64;
    let mut block_tokens = 0u64;
    for m in &msgs {
        if block_start == 0 || m.ts >= block_start + BLOCK_SECS {
            block_start = m.ts - m.ts % 3600;
            block_tokens = 0;
        }
        block_tokens += m.billed;
    }
    let active = block_start != 0 && now < block_start + BLOCK_SECS;
    let today = || msgs.iter().filter(|m| m.mine && now.saturating_sub(m.ts) <= DAY_SECS);
    let day_tokens = today().map(|m| m.billed).sum();
    let (input, cached) = today().fold((0u64, 0u64), |(i, c), m| (i + m.input, c + m.cache_read));
    let cache_hit = if input > 0 { cached as f64 / input as f64 } else { 0.0 };
    let (ctx_updated_at, ctx_tokens, model) = latest_ctx.unwrap_or_default();
    let ctx_window = ctx_window_for(&model, &configured_model(root, ws), max_ctx.max(ctx_tokens));
    Some(ClaudeUsage {
        block_tokens: if active { block_tokens } else { 0 },
        block_resets_at: if active { block_start + BLOCK_SECS } else { 0 },
        day_tokens,
        cache_hit,
        ctx_tokens,
        ctx_window,
        ctx_updated_at,
        model,
        ..Default::default()
    })
}

fn same_path(a: &str, b: &Path) -> bool {
    let norm = |s: &str| s.trim_start_matches(r"\\?\").replace('\\', "/").trim_end_matches('/').to_lowercase();
    norm(a) == norm(&b.to_string_lossy())
}

fn codex_usage(root: &Path, ws: &Path, now: u64) -> Option<CodexUsage> {
    if !root.is_dir() {
        return None;
    }
    let mut out = CodexUsage::default();
    let mut seen = false;
    let mut newest_limits = 0u64;
    let mut newest_ctx = 0u64;
    let mut guard = lock_files(&CODEX_FILES);
    let cache = guard.get_or_insert_with(HashMap::new);
    let mut live = HashSet::new();
    for (file, mtime) in recent_jsonl(root, now, DAY_SECS) {
        let st = cache.entry(file.clone()).or_default();
        refresh(st, |s| &mut s.offset, &file, codex_line);
        if st.cwd.as_deref().is_some_and(|c| same_path(c, ws)) {
            seen = true;
            out.day_tokens += st.total;
            if let Some((c, w)) = st.ctx {
                if mtime >= newest_ctx {
                    newest_ctx = mtime;
                    out.ctx_tokens = c;
                    out.ctx_window = w;
                }
            }
        }
        // Rate limits belong to the account, so any session's latest reading will do.
        if let Some((p, s)) = &st.limits {
            seen = true;
            if mtime >= newest_limits {
                newest_limits = mtime;
                out.primary = p.clone().filter(|w| w.resets_at == 0 || w.resets_at > now);
                out.secondary = s.clone().filter(|w| w.resets_at == 0 || w.resets_at > now);
            }
        }
        live.insert(file);
    }
    prune(cache, &live);
    seen.then_some(out)
}

/// `2026-11-28T12:54:00.123Z` / `2026-11-28T12:54:00.123456+05:30` -> unix seconds.
fn parse_iso(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |a: usize, z: usize| s.get(a..z)?.parse::<i64>().ok();
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // Optional fraction, then `Z`, `+HH:MM` / `-HH:MM`, or nothing (UTC).
    let rest = s.get(19..).unwrap_or("").trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match rest.as_bytes().first() {
        Some(&sign @ (b'+' | b'-')) => {
            let oh = rest.get(1..3)?.parse::<i64>().ok()?;
            let om = rest.get(4..6).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
            let o = oh * 3600 + om * 60;
            if sign == b'+' { o } else { -o }
        }
        _ => 0,
    };
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + sec - offset).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso_timestamps() {
        assert_eq!(parse_iso("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso("2026-11-28T12:54:00.123Z"), Some(1_795_870_440));
        assert_eq!(parse_iso("2026-11-28T12:54:00.123456+00:00"), Some(1_795_870_440));
        assert_eq!(parse_iso("2026-11-28T18:24:00+05:30"), Some(1_795_870_440));
        assert_eq!(parse_iso("2026-11-28T07:54:00-05:00"), Some(1_795_870_440));
    }

    #[test]
    fn parses_oauth_quota() {
        let v: Value = serde_json::from_str(
            r#"{"five_hour":{"utilization":37.0,"resets_at":"2026-11-28T12:54:00.5+00:00"},
                "seven_day":{"utilization":26,"resets_at":null},
                "seven_day_opus":null,
                "seven_day_sonnet":{"utilization":24.0,"resets_at":"2026-11-28T12:54:00Z"}}"#,
        )
        .unwrap();
        let q = parse_quota(&v).unwrap();
        assert_eq!(q.five_hour, Some(QuotaWindow { used_percent: 37.0, resets_at: 1_795_870_440 }));
        assert_eq!(q.seven_day, Some(QuotaWindow { used_percent: 26.0, resets_at: 0 }));
        assert_eq!(q.seven_day_opus, None);
        assert_eq!(q.seven_day_sonnet.map(|w| w.used_percent), Some(24.0));
        assert!(parse_quota(&serde_json::json!({ "error": "x" })).is_none());
    }

    #[test]
    fn detects_context_window() {
        assert_eq!(ctx_window_for("claude-opus-5-5", "", 169_000), 200_000);
        assert_eq!(ctx_window_for("claude-opus-5-5", "opus[1m]", 169_000), 1_000_000);
        assert_eq!(ctx_window_for("claude-opus-5-5", "sonnet[1m]", 169_000), 200_000);
        assert_eq!(ctx_window_for("claude-opus-5-5[1m]", "", 10), 1_000_000);
        assert_eq!(ctx_window_for("claude-opus-5-5", "", 250_000), 1_000_000);
    }

    #[test]
    fn encodes_claude_project_dir() {
        assert_eq!(
            claude_dir_name(Path::new(r"C:\Users\user\Documents\Developer\vireo")),
            "C--Users-user-Documents-Developer-vireo"
        );
    }

    #[test]
    fn reads_only_appended_complete_lines() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("vireo-usage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let line = |id: &str, out: u64| {
            format!(
                r#"{{"timestamp":"2026-11-28T12:00:00Z","message":{{"id":"{id}","model":"m","content":[{{"text":"a \"usage\" mention"}}],"usage":{{"input_tokens":1,"output_tokens":{out}}}}}}}"#
            )
        };
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{}", line("a", 1)).unwrap();
        write!(f, "{}", &line("b", 5)[..20]).unwrap(); // still being written
        f.flush().unwrap();

        let mut st = ClaudeFile::default();
        refresh(&mut st, |s| &mut s.offset, &path, claude_line);
        assert_eq!(st.by_id.len(), 1);
        assert_eq!(st.by_id["a"].billed, 2);

        // Finish the partial line and stream an update of message "a".
        writeln!(f, "{}", &line("b", 5)[20..]).unwrap();
        writeln!(f, "{}", line("a", 9)).unwrap();
        f.flush().unwrap();
        refresh(&mut st, |s| &mut s.offset, &path, claude_line);
        assert_eq!(st.by_id.len(), 2);
        assert_eq!(st.by_id["a"].billed, 10);
        assert_eq!(st.by_id["b"].billed, 6);
        assert_eq!(st.offset, std::fs::metadata(&path).unwrap().len());

        // Rewritten shorter: parsed again from scratch.
        drop(f);
        std::fs::write(&path, format!("{}\n", line("c", 1))).unwrap();
        refresh(&mut st, |s| &mut s.offset, &path, claude_line);
        assert_eq!(st.by_id.keys().collect::<Vec<_>>(), vec!["c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
