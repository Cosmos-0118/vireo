//! Plan limits (5-hour and weekly %) for Claude Code and Antigravity.
//!
//! - Claude: the OAuth usage endpoint Claude Code's `/usage` screen uses, with the access token
//!   Claude Code stored. The token is only read, never refreshed: refreshing would rotate it under
//!   Claude Code's feet. The endpoint rate-limits hard (a 429 right after one success is normal).
//! - Antigravity: the quota summary its running language server serves on localhost. Antigravity
//!   writes a discovery file (`<data dir>/daemon/*.json`: port + CSRF token) for local clients.
//!
//! Each source is polled on its own schedule. A failed poll (rate limited, offline, token
//! expired, app closed) keeps showing the last good reading, marked with when it was taken, until
//! its windows reset or it is too old to trust. Readings are saved to disk so a restart shows them
//! straight away. A change to the source's file (Claude Code refreshed its token, Antigravity
//! started) skips any backoff.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex as AsyncMutex;

use super::{claude_config_dir, parse_iso, ClaudeQuota, QuotaWindow};

/// A reading older than this is dropped rather than shown as stale.
const MAX_STALE_SECS: u64 = 12 * 3600;

/// `skip_spend=1` is the limits-only read Claude Code itself uses for the 5-hour/weekly windows.
const CLAUDE_URL: &str = "https://api.anthropic.com/api/oauth/usage?skip_spend=1";
/// The endpoint sends no rate-limit headers, so the budget was measured: polling every 60 s gets a
/// few answers and then a 429 (about 5 minutes in); after a 5-minute pause it answers again.
/// Claude Code reads the same endpoint with the same token on demand (`/usage`, limit warnings),
/// so one read per 3 minutes leaves it room. After a 429 (`Retry-After: 0`) wait 5 minutes like
/// Claude Code does (a positive Retry-After wins), doubling while it keeps refusing.
const CLAUDE_POLICY: Policy = Policy {
    ok: Duration::from_secs(3 * 60),
    base: Duration::from_secs(5 * 60),
    max: Duration::from_secs(30 * 60),
};
const AGY_POLICY: Policy = Policy {
    ok: Duration::from_secs(45),
    base: Duration::from_secs(30),
    max: Duration::from_secs(5 * 60),
};
const AGY_SERVICE: &str = "exa.language_server_pb.LanguageServerService";
/// Newest discovery files tried per poll; older ones belong to servers that have exited.
const AGY_MAX_SERVERS: usize = 6;

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct ClaudeLimits {
    pub quota: ClaudeQuota,
    /// Subscription type Claude Code recorded at sign-in ("pro", "max", ...).
    pub plan: String,
}

/// One Antigravity model group; its models share a 5-hour and a weekly limit.
#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct AgyQuotaGroup {
    /// "Gemini Models", "Claude and GPT models", ...
    pub name: String,
    /// Display names of the models in the group ("Gemini 4 Neon", ...).
    pub models: Vec<String>,
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct AgyLimits {
    pub groups: Vec<AgyQuotaGroup>,
    /// "Pro", "Ultra", ...
    pub plan: String,
}

/// What the status bar gets: the latest usable reading and why the last poll did or did not
/// refresh it.
pub struct Reading<T> {
    pub value: Option<T>,
    /// Claude: "ok", "no_credentials", "expired", "rate_limited", "error".
    /// Antigravity: "ok", "not_running", "error".
    pub status: &'static str,
    /// When `value` was fetched (unix seconds); 0 when there is none.
    pub updated_at: u64,
}

trait Expire: Sized {
    /// The reading with windows that have since reset removed; None when nothing is left.
    fn unexpired(&self, now: u64) -> Option<Self>;
}

fn live(w: &Option<QuotaWindow>, now: u64) -> Option<QuotaWindow> {
    w.clone().filter(|w| w.resets_at == 0 || w.resets_at > now)
}

impl Expire for ClaudeLimits {
    fn unexpired(&self, now: u64) -> Option<Self> {
        let q = &self.quota;
        let quota = ClaudeQuota {
            five_hour: live(&q.five_hour, now),
            seven_day: live(&q.seven_day, now),
            seven_day_opus: live(&q.seven_day_opus, now),
            seven_day_sonnet: live(&q.seven_day_sonnet, now),
        };
        (quota.five_hour.is_some() || quota.seven_day.is_some()).then(|| ClaudeLimits { quota, plan: self.plan.clone() })
    }
}

impl Expire for AgyLimits {
    fn unexpired(&self, now: u64) -> Option<Self> {
        let groups: Vec<_> = self
            .groups
            .iter()
            .map(|g| AgyQuotaGroup { five_hour: live(&g.five_hour, now), weekly: live(&g.weekly, now), ..g.clone() })
            .filter(|g| g.five_hour.is_some() || g.weekly.is_some())
            .collect();
        (!groups.is_empty()).then(|| AgyLimits { groups, plan: self.plan.clone() })
    }
}

struct Policy {
    /// Wait after a good reading.
    ok: Duration,
    /// First wait after a failure that backs off; doubles per failure up to `max`.
    base: Duration,
    max: Duration,
}

enum Outcome<T> {
    Ok(T),
    Fail {
        status: &'static str,
        /// Wait at least this long (a server's Retry-After, or the fixed recheck for a local cause).
        min_wait: Duration,
        /// Back off exponentially (remote failures) instead of rechecking at `min_wait`.
        backoff: bool,
    },
}

impl<T> Outcome<T> {
    fn local(status: &'static str, wait: u64) -> Self {
        Outcome::Fail { status, min_wait: Duration::from_secs(wait), backoff: false }
    }
    fn remote(status: &'static str, min_wait: Duration) -> Self {
        Outcome::Fail { status, min_wait, backoff: true }
    }
}

/// Statuses as `&'static str`, for those read back from disk.
const STATUSES: [&str; 7] = ["ok", "no_credentials", "expired", "rate_limited", "error", "not_running", "pending"];

fn static_status(s: &str) -> &'static str {
    STATUSES.into_iter().find(|x| *x == s).unwrap_or("error")
}

/// One source's poll state. It lives in memory and in the store, so restarts and other Vireo
/// windows share it: nobody asks before `next`, and a newer reading saved by one is used by all.
#[derive(Clone, Serialize, Deserialize)]
#[serde(bound = "T: Serialize + DeserializeOwned")]
struct Poller<T> {
    /// When `good` was fetched (unix seconds); 0 when there is none.
    at: u64,
    good: Option<T>,
    status: String,
    /// Don't ask before this (unix seconds).
    next: u64,
    /// Consecutive remote failures, for the backoff.
    failures: u32,
    /// The source file's mtime at the last poll; a change makes the next poll due at once.
    #[serde(skip)]
    gate: Option<SystemTime>,
}

impl<T: Clone + Expire + Serialize + DeserializeOwned> Poller<T> {
    fn new() -> Self {
        Poller { at: 0, good: None, status: "pending".into(), next: 0, failures: 0, gate: None }
    }

    fn load(key: &str) -> Self {
        store_load(key).unwrap_or_else(Self::new)
    }

    fn due(&self, gate: Option<SystemTime>, now: u64) -> bool {
        // A changed source file (Claude Code signed in again / refreshed its token, Antigravity
        // started) answers a local cause at once. It never cuts short a server's rate limit.
        let local_cause = matches!(self.status.as_str(), "no_credentials" | "expired" | "not_running");
        now >= self.next || (local_cause && gate.is_some() && gate != self.gate)
    }

    /// Takes what another process (or this one before a restart) saved, when it is newer.
    fn sync(&mut self, key: &str) {
        let Some(saved) = store_load::<Self>(key) else { return };
        if saved.at > self.at {
            self.at = saved.at;
            self.good = saved.good;
        }
        if saved.next > self.next {
            self.next = saved.next;
            self.status = saved.status;
            self.failures = saved.failures;
        }
    }

    fn record(&mut self, out: Outcome<T>, gate: Option<SystemTime>, policy: &Policy, key: &str) {
        let now = unix_now();
        self.gate = gate;
        match out {
            Outcome::Ok(v) => {
                self.at = now;
                self.good = Some(v);
                self.status = "ok".into();
                self.failures = 0;
                self.next = now + policy.ok.as_secs();
            }
            Outcome::Fail { status, min_wait, backoff } => {
                let wait = if backoff {
                    self.failures = self.failures.saturating_add(1);
                    let exp = policy.base.saturating_mul(1u32 << (self.failures - 1).min(8)).min(policy.max);
                    exp.max(min_wait).min(Duration::from_secs(3600))
                } else {
                    min_wait
                };
                self.status = status.into();
                self.next = now + wait.as_secs();
            }
        }
        store_save(key, self);
    }

    fn reading(&self) -> Reading<T> {
        let now = unix_now();
        let value = self
            .good
            .as_ref()
            .filter(|_| now.saturating_sub(self.at) <= MAX_STALE_SECS)
            .and_then(|v| v.unexpired(now));
        Reading {
            updated_at: if value.is_some() { self.at } else { 0 },
            value,
            status: static_status(&self.status),
        }
    }
}

async fn poll<T, F, Fut>(
    cell: &'static OnceLock<AsyncMutex<Poller<T>>>,
    key: &'static str,
    policy: &Policy,
    gate: Option<SystemTime>,
    fetch: F,
) -> Reading<T>
where
    T: Clone + Expire + Serialize + DeserializeOwned,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Outcome<T>>,
{
    // Held across the fetch so concurrent requests share one call instead of tripping rate limits.
    let mut p = cell.get_or_init(|| AsyncMutex::new(Poller::load(key))).lock().await;
    if p.due(gate, unix_now()) {
        p.sync(key);
        if p.due(gate, unix_now()) {
            let out = fetch().await;
            p.record(out, gate, policy, key);
        }
    }
    p.reading()
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

// ---------------------------------------------------------------------------------------------
// Persistence: `<state dir>/agent_limits.json` = { "<key>": Poller }

static STORE_LOCK: Mutex<()> = Mutex::new(());

fn store_path() -> Option<PathBuf> {
    if cfg!(test) {
        return Some(std::env::temp_dir().join(format!("vireo-agent-limits-test-{}.json", std::process::id())));
    }
    Some(crate::state::state_dir()?.join("agent_limits.json"))
}

fn store_load<T: DeserializeOwned>(key: &str) -> Option<T> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let v: Value = serde_json::from_slice(&std::fs::read(store_path()?).ok()?).ok()?;
    serde_json::from_value(v.get(key)?.clone()).ok()
}

/// Best effort: a failed write only costs sharing with other windows and restarts.
fn store_save<T: Serialize>(key: &str, entry: &T) {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = store_path() else { return };
    let mut root = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()));
    let Ok(entry) = serde_json::to_value(entry) else { return };
    root[key] = entry;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Per-process temp name: two Vireo processes may save at once.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, root.to_string()).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------------------------------------
// Claude

static CLAUDE: OnceLock<AsyncMutex<Poller<ClaudeLimits>>> = OnceLock::new();

fn claude_credentials() -> Option<PathBuf> {
    // macOS keeps these in the Keychain instead; reading it would prompt, so only the file is used.
    Some(claude_config_dir()?.join(".credentials.json"))
}

pub async fn claude(client: &reqwest::Client) -> Reading<ClaudeLimits> {
    let gate = claude_credentials().as_deref().and_then(mtime);
    poll(&CLAUDE, "claude", &CLAUDE_POLICY, gate, || fetch_claude(client)).await
}

async fn fetch_claude(client: &reqwest::Client) -> Outcome<ClaudeLimits> {
    let Some(path) = claude_credentials() else { return Outcome::local("no_credentials", 60) };
    let Ok(text) = tokio::fs::read_to_string(&path).await else { return Outcome::local("no_credentials", 60) };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return Outcome::local("no_credentials", 30) };
    let Some(oauth) = v.get("claudeAiOauth") else { return Outcome::local("no_credentials", 60) };
    let plan = oauth.get("subscriptionType").and_then(Value::as_str).unwrap_or("").to_string();
    let Some(token) = oauth.get("accessToken").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
        return Outcome::local("no_credentials", 60);
    };
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    if oauth.get("expiresAt").and_then(Value::as_u64).is_some_and(|exp| exp <= now_ms) {
        // Claude Code refreshes it on its next run; the credentials file's mtime wakes us then.
        return Outcome::local("expired", 60);
    }
    let resp = client
        .get(CLAUDE_URL)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header(reqwest::header::USER_AGENT, concat!("vireo/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(8))
        .send()
        .await;
    let r = match resp {
        Ok(r) => r,
        Err(_) => return Outcome::remote("error", Duration::ZERO),
    };
    let status = r.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = r
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        return Outcome::remote("rate_limited", Duration::from_secs(retry_after));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Outcome::remote("expired", Duration::ZERO);
    }
    if !status.is_success() {
        return Outcome::remote("error", Duration::ZERO);
    }
    match r.json::<Value>().await.ok().as_ref().and_then(parse_claude) {
        Some(quota) => Outcome::Ok(ClaudeLimits { quota, plan }),
        None => Outcome::remote("error", Duration::ZERO),
    }
}

/// `{ five_hour: { utilization, resets_at }, seven_day: {...}, seven_day_opus, seven_day_sonnet }`
pub(super) fn parse_claude(v: &Value) -> Option<ClaudeQuota> {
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

// ---------------------------------------------------------------------------------------------
// Antigravity

static AGY: OnceLock<AsyncMutex<Poller<AgyLimits>>> = OnceLock::new();
/// Plan name per CSRF token (one per server run), so `GetUserStatus` is asked once.
static AGY_PLAN: Mutex<Option<(String, String)>> = Mutex::new(None);

/// `daemon/*.json` a running Antigravity language server writes for local clients.
#[derive(Deserialize)]
struct HubFile {
    #[serde(rename = "httpPort", default)]
    http_port: Option<u16>,
    #[serde(rename = "csrfToken", default)]
    csrf_token: Option<String>,
}

struct Server {
    port: u16,
    token: String,
}

/// Discovery files under each Antigravity data dir, newest first.
fn agy_servers(data_dirs: &[PathBuf]) -> (Vec<Server>, Option<SystemTime>) {
    let mut found: Vec<(SystemTime, Server)> = Vec::new();
    for dir in data_dirs {
        let Ok(rd) = std::fs::read_dir(dir.join("daemon")) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let Some(m) = e.metadata().ok().and_then(|m| m.modified().ok()) else { continue };
            let Some(hub) = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<HubFile>(&b).ok()) else {
                continue;
            };
            if let (Some(port), Some(token)) = (hub.http_port, hub.csrf_token.filter(|t| !t.is_empty())) {
                found.push((m, Server { port, token }));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let newest = found.first().map(|(m, _)| *m);
    found.truncate(AGY_MAX_SERVERS);
    (found.into_iter().map(|(_, s)| s).collect(), newest)
}

fn agy_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    // Localhost only: never through a proxy. A dead port refuses at once; a live one answers fast.
    C.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(800))
            .timeout(Duration::from_secs(4))
            .build()
            .unwrap_or_default()
    })
}

enum Rpc {
    /// Nothing listening (or not answering): a server that has exited.
    Down,
    /// Answered with an error (bad token, unknown method) or an unreadable body.
    Rejected,
    Body(Value),
}

async fn agy_rpc(s: &Server, method: &str) -> Rpc {
    let resp = agy_client()
        .post(format!("http://127.0.0.1:{}/{AGY_SERVICE}/{method}", s.port))
        .header("Connect-Protocol-Version", "1")
        .header("X-Codeium-Csrf-Token", &s.token)
        .json(&serde_json::json!({
            "metadata": { "ideName": "antigravity", "extensionName": "antigravity", "locale": "en" }
        }))
        .send()
        .await;
    match resp {
        Err(_) => Rpc::Down,
        Ok(r) if !r.status().is_success() => Rpc::Rejected,
        Ok(r) => r.json::<Value>().await.map_or(Rpc::Rejected, Rpc::Body),
    }
}

pub async fn antigravity(data_dirs: &[PathBuf]) -> Reading<AgyLimits> {
    let (servers, newest) = agy_servers(data_dirs);
    poll(&AGY, "antigravity", &AGY_POLICY, newest, || fetch_antigravity(servers)).await
}

async fn fetch_antigravity(servers: Vec<Server>) -> Outcome<AgyLimits> {
    let mut failed = false;
    for s in &servers {
        let groups = match agy_rpc(s, "RetrieveUserQuotaSummary").await {
            Rpc::Down => continue,
            // A stale file whose port now belongs to another server rejects the old token.
            Rpc::Rejected => {
                failed = true;
                continue;
            }
            Rpc::Body(v) => match parse_agy(&v) {
                Some(g) => g,
                None => {
                    failed = true;
                    continue;
                }
            },
        };
        return Outcome::Ok(AgyLimits { groups, plan: agy_plan(s).await });
    }
    if failed {
        Outcome::remote("error", Duration::ZERO)
    } else {
        Outcome::local("not_running", 20)
    }
}

async fn agy_plan(s: &Server) -> String {
    if let Some((tok, plan)) = AGY_PLAN.lock().ok().and_then(|g| g.clone()) {
        if tok == s.token {
            return plan;
        }
    }
    let Rpc::Body(v) = agy_rpc(s, "GetUserStatus").await else { return String::new() };
    let plan = v
        .pointer("/userStatus/planStatus/planInfo/planName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Ok(mut g) = AGY_PLAN.lock() {
        *g = Some((s.token.clone(), plan.clone()));
    }
    plan
}

/// `{ response: { groups: [{ displayName, description: "Models within this group: A, B",
/// buckets: [{ window: "5h" | "weekly", remainingFraction, resetTime }] }] } }`
pub(super) fn parse_agy(v: &Value) -> Option<Vec<AgyQuotaGroup>> {
    let root = v.get("response").unwrap_or(v);
    let mut out = Vec::new();
    for g in root.get("groups")?.as_array()? {
        let s = |k: &str| g.get(k).and_then(Value::as_str).unwrap_or("");
        let models = s("description")
            .split_once(':')
            .map(|(_, list)| list.split(',').map(|m| m.trim().trim_end_matches('.').to_string()).filter(|m| !m.is_empty()).collect())
            .unwrap_or_default();
        let mut group = AgyQuotaGroup { name: s("displayName").to_string(), models, ..Default::default() };
        for b in g.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let bs = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").to_lowercase();
            let (window, id) = (bs("window"), bs("bucketId"));
            // Proto3 JSON leaves out zero values: a bucket without `remainingFraction` is used up.
            let remaining = b.get("remainingFraction").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 1.0);
            let w = QuotaWindow {
                used_percent: ((1.0 - remaining) * 100.0).clamp(0.0, 100.0),
                resets_at: b.get("resetTime").and_then(Value::as_str).and_then(parse_iso).unwrap_or(0),
            };
            if window == "5h" || (window.is_empty() && id.ends_with("5h")) {
                group.five_hour = Some(w);
            } else if window.contains("week") || (window.is_empty() && id.contains("week")) {
                group.weekly = Some(w);
            }
        }
        if group.five_hour.is_some() || group.weekly.is_some() {
            out.push(group);
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_oauth_quota() {
        let v: Value = serde_json::from_str(
            r#"{"five_hour":{"utilization":37.0,"resets_at":"2026-11-28T12:54:00.5+00:00"},
                "seven_day":{"utilization":26,"resets_at":null},
                "seven_day_opus":null,
                "seven_day_sonnet":{"utilization":24.0,"resets_at":"2026-11-28T12:54:00Z"}}"#,
        )
        .unwrap();
        let q = parse_claude(&v).unwrap();
        assert_eq!(q.five_hour, Some(QuotaWindow { used_percent: 37.0, resets_at: 1_795_870_440 }));
        assert_eq!(q.seven_day, Some(QuotaWindow { used_percent: 26.0, resets_at: 0 }));
        assert_eq!(q.seven_day_opus, None);
        assert_eq!(q.seven_day_sonnet.map(|w| w.used_percent), Some(24.0));
        assert!(parse_claude(&serde_json::json!({ "error": "x" })).is_none());
    }

    #[test]
    fn parses_antigravity_quota_summary() {
        let v: Value = serde_json::from_str(
            r#"{"response":{"groups":[
                {"displayName":"Gemini Models","description":"Models within this group: Gemini 4 Neon, Gemini 3.8 Flash",
                 "buckets":[{"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.25,"resetTime":"2026-11-28T12:54:00Z"},
                            {"bucketId":"gemini-5h","window":"5h","resetTime":"2026-11-28T12:54:00Z"}]},
                {"displayName":"Claude and GPT models","description":"Models within this group: Claude Opus 5.5",
                 "buckets":[{"bucketId":"3p-weekly","window":"weekly","remainingFraction":1},{"bucketId":"3p-5h","remainingFraction":1}]},
                {"displayName":"Empty","buckets":[]}]}}"#,
        )
        .unwrap();
        let g = parse_agy(&v).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].name, "Gemini Models");
        assert_eq!(g[0].models, vec!["Gemini 4 Neon", "Gemini 3.8 Flash"]);
        assert_eq!(g[0].weekly, Some(QuotaWindow { used_percent: 75.0, resets_at: 1_795_870_440 }));
        // Missing remainingFraction is proto3's zero: the limit is used up.
        assert_eq!(g[0].five_hour.as_ref().map(|w| w.used_percent), Some(100.0));
        // Window falls back to the bucket id; an untouched window has no reset time.
        assert_eq!(g[1].five_hour, Some(QuotaWindow { used_percent: 0.0, resets_at: 0 }));
        assert!(parse_agy(&serde_json::json!({ "response": {} })).is_none());
    }

    fn win(pct: f64, resets_at: u64) -> Option<QuotaWindow> {
        Some(QuotaWindow { used_percent: pct, resets_at })
    }

    #[test]
    fn stale_readings_drop_reset_windows() {
        let now = unix_now();
        let l = ClaudeLimits {
            quota: ClaudeQuota { five_hour: win(40.0, now - 1), seven_day: win(60.0, now + 3600), ..Default::default() },
            plan: "pro".into(),
        };
        let u = l.unexpired(now).unwrap();
        assert_eq!(u.quota.five_hour, None);
        assert_eq!(u.quota.seven_day, win(60.0, now + 3600));
        let gone = ClaudeLimits { quota: ClaudeQuota { five_hour: win(1.0, now - 1), ..Default::default() }, plan: String::new() };
        assert!(gone.unexpired(now).is_none());

        let a = AgyLimits {
            groups: vec![
                AgyQuotaGroup { name: "a".into(), five_hour: win(5.0, now - 1), ..Default::default() },
                AgyQuotaGroup { name: "b".into(), five_hour: win(5.0, now - 1), weekly: win(9.0, 0), ..Default::default() },
            ],
            plan: String::new(),
        };
        let u = a.unexpired(now).unwrap();
        assert_eq!(u.groups.len(), 1);
        assert_eq!(u.groups[0].name, "b");
        assert_eq!(u.groups[0].five_hour, None);
    }

    #[test]
    fn keeps_last_good_reading_through_failures() {
        let now = unix_now();
        let key = "test_keeps_last_good";
        let good = ClaudeLimits { quota: ClaudeQuota { seven_day: win(50.0, now + 3600), ..Default::default() }, plan: "max".into() };
        let mut p: Poller<ClaudeLimits> = Poller::new();
        p.at = now - 30;
        p.good = Some(good.clone());
        // A 429 with `Retry-After: 0` waits the policy's 5 minutes, like Claude Code.
        p.record(Outcome::remote("rate_limited", Duration::ZERO), None, &CLAUDE_POLICY, key);
        let r = p.reading();
        assert_eq!(r.status, "rate_limited");
        assert_eq!(r.value, Some(good));
        assert_eq!(r.updated_at, now - 30);
        assert!(p.next >= now + 300 && p.next <= now + 301);
        assert!(!p.due(None, unix_now()));
        // It doubles while the endpoint keeps refusing; a longer Retry-After wins.
        p.record(Outcome::remote("rate_limited", Duration::ZERO), None, &CLAUDE_POLICY, key);
        assert!(p.next >= now + 600);
        p.record(Outcome::remote("rate_limited", Duration::from_secs(3000)), None, &CLAUDE_POLICY, key);
        assert!(p.next >= now + 3000);
        // A refreshed token does not cut a rate limit short, but does end an expiry.
        assert!(!p.due(Some(SystemTime::now()), unix_now()));
        p.record(Outcome::local("expired", 60), None, &CLAUDE_POLICY, key);
        assert!(p.due(Some(SystemTime::now()), unix_now()));
        // Too old to trust: dropped.
        p.at = now - MAX_STALE_SECS - 1;
        assert!(p.reading().value.is_none());
    }

    #[test]
    fn shares_schedule_and_readings_through_the_store() {
        let now = unix_now();
        let key = "test_shares_store";
        let good = ClaudeLimits { quota: ClaudeQuota { five_hour: win(10.0, now + 3600), ..Default::default() }, plan: String::new() };
        // Window A reads, then gets rate limited.
        let mut a: Poller<ClaudeLimits> = Poller::new();
        a.record(Outcome::Ok(good.clone()), None, &CLAUDE_POLICY, key);
        a.record(Outcome::remote("rate_limited", Duration::ZERO), None, &CLAUDE_POLICY, key);
        // Window B (or A after a restart) starts with A's reading and won't ask before A's `next`.
        let mut b: Poller<ClaudeLimits> = Poller::load(key);
        assert_eq!(b.good, Some(good));
        assert_eq!(b.reading().status, "rate_limited");
        assert!(!b.due(None, unix_now()));
        // A fresh process that was due adopts the later schedule on sync.
        let mut c: Poller<ClaudeLimits> = Poller::new();
        assert!(c.due(None, unix_now()));
        c.sync(key);
        assert!(!c.due(None, unix_now()));
        b.next = 0;
        assert!(b.due(None, unix_now()));
    }
}
