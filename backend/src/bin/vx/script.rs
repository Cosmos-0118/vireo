//! `run`: "Code Mode" for vx. The model writes one small JavaScript program that calls the other
//! vx ops as functions (`vx.search(...)`, `vx.json.xref(...)`, `vx.edit(...)`, ...), filters and
//! combines the results locally, and only the program's final value comes back. That replaces N
//! model round-trips with one.
//!
//! The sandbox is a bare QuickJS context (no `fs`, `os`, `std`, `fetch`, `process`, `require`, no
//! module loader): every capability is a `vx.*` call, which goes through `run_op` / `run_op_json`,
//! so journaling, `undo`, workspace checks and the read-only gate behave exactly as they do for
//! direct tool calls. The heap (64 MB), the stack (512 KB) and the JS run time are hard-capped.
//! This lives in the `vx` binary only, so `vireo` itself carries no JS engine.

use rquickjs::{
    context::EvalOptions, CatchResultExt, CaughtError, Context, Ctx, Function, Promise, Runtime, Undefined,
    Value as Js,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::code_intel::{self, run_op, run_op_json, with_output_budget, JSON_OPS};

/// Ops a script may call. `release` (publishes) and `run` (recursion) are deliberately absent.
const OPS: &[&str] = &[
    "map", "outline", "view", "search", "xref", "git", "explore", "edit", "apply", "replace", "symbol", "create",
    "check", "ast", "undo",
];
const MAX_CALLS: usize = 200;
const MAX_BATCH: usize = 32;
const MAX_THREADS: usize = 8;
const MAX_SCRIPT: usize = 64 * 1024;
const MAX_LOG: usize = 64 * 1024;
/// Output budget of each `vx.*` call: scripts read big results into JS memory and filter them there.
const WORK_BUDGET: usize = 256 * 1024;
const HEAP_LIMIT: usize = 64 * 1024 * 1024;
const STACK_LIMIT: usize = 512 * 1024;
/// OS stack of the interpreter thread (QuickJS itself stops at `STACK_LIMIT`; the rest is for host calls).
const THREAD_STACK: usize = 8 * 1024 * 1024;
const DEFAULT_TIMEOUT_SECS: f64 = 15.0;
/// A script that runs `vx.check` may wait on builds, so its wall-clock cap is raised to this.
const CHECK_WALL_MS: u64 = 180_000;

const STOP_NONE: u8 = 0;
const STOP_CPU: u8 = 1;
const STOP_WALL: u8 = 2;

#[derive(Default)]
struct Logs {
    lines: Vec<String>,
    bytes: usize,
    cut: bool,
}

/// State shared by the interpreter thread, the interrupt handler and `vx.all` workers.
struct Shared {
    ws: std::path::PathBuf,
    cwd: Option<String>,
    read_only: bool,
    mcp: bool,
    start: Instant,
    cpu_limit: Duration,
    wall_ms: AtomicU64,
    /// Microseconds spent inside host calls: they do not count against the JS CPU limit.
    host_us: AtomicU64,
    calls: AtomicUsize,
    stop: AtomicU8,
    logs: Mutex<Logs>,
}

fn str_of<'a>(a: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| a.get(*k).and_then(Value::as_str)).map(str::trim).filter(|s| !s.is_empty())
}

/// True for calls that cannot change the repo or working tree.
fn is_read_only(op: &str, a: &Value) -> bool {
    match op {
        "map" | "outline" | "view" | "search" | "xref" | "explore" => true,
        "git" => code_intel::is_read_only_git(
            str_of(a, &["action", "command"]).unwrap_or("status"),
            str_of(a, &["subcommand", "op"]),
        ),
        "ast" => str_of(a, &["rewrite", "replacement"]).is_none(),
        _ => false,
    }
}

/// `vx.search("foo")` -> `{query: "foo"}`: a bare string fills the op's main parameter.
fn shorthand(op: &str, args: Value) -> Value {
    let key = match (&args, op) {
        (Value::String(_), "search" | "map") => "query",
        (Value::String(_), "xref") => "symbol",
        (Value::String(_), "view" | "outline") => "path",
        (Value::String(_), "git") => "action",
        (Value::String(_), "check") => "cmd",
        (Value::String(_), "ast") => "pattern",
        _ => return if args.is_null() { json!({}) } else { args },
    };
    json!({ key: args })
}

/// `vx.check` in an MCP script backgrounds long builds before the host's own tool timeout fires and
/// lets the build itself outlive one call, like a direct `check` tool call.
fn check_defaults(a: &mut Value) {
    if let Some(o) = a.as_object_mut() {
        o.entry("wait").or_insert(json!(60));
        if o.get("job").is_none() {
            o.entry("timeout").or_insert(json!(900));
        }
    }
}

impl Shared {
    fn timed<T>(&self, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let r = f();
        self.host_us.fetch_add(t.elapsed().as_micros() as u64, Relaxed);
        r
    }

    /// One `vx.<op>` / `vx.json.<op>` call. Errors come back as ready-to-throw messages.
    fn call_one(&self, json: bool, op: &str, args: Value) -> Result<Value, String> {
        let label = if json { format!("vx.json.{op}") } else { format!("vx.{op}") };
        let known = if json { JSON_OPS.contains(&op) } else { OPS.contains(&op) };
        if !known {
            return Err(if json {
                format!("{label} is not available (structured ops: {})", JSON_OPS.join(", "))
            } else {
                format!("{label} is not available in scripts")
            });
        }
        let mut a = shorthand(op, args);
        let ro = is_read_only(op, &a);
        if json && !ro {
            return Err(format!("{label} is read-only; use vx.{op} to change the repo"));
        }
        if self.read_only && !ro {
            return Err(format!("{label} is disabled in read-only mode"));
        }
        if self.calls.fetch_add(1, Relaxed) >= MAX_CALLS {
            return Err(format!("script exceeded {MAX_CALLS} vx calls"));
        }
        if op == "check" {
            self.wall_ms.fetch_max(CHECK_WALL_MS, Relaxed);
            if self.mcp {
                check_defaults(&mut a);
            }
        }
        if let (Some(c), Some(o)) = (&self.cwd, a.as_object_mut()) {
            o.entry("cwd").or_insert_with(|| json!(c));
        }
        with_output_budget(WORK_BUDGET, || {
            if json {
                run_op_json(&self.ws, op, &a)
            } else {
                run_op(&self.ws, op, &a).map(Value::String)
            }
        })
        .map_err(|e| format!("{label} failed: {e}"))
    }

    /// `vx.all` / `vx.allSettled`: a batch of `[op, args]` / `{op, ...args}` calls. When every call is
    /// read-only they run concurrently (8 at a time, results in input order); a batch with any write
    /// runs sequentially so edits and journal updates never race.
    fn batch(&self, payload: &str, settled: bool) -> Result<Vec<Result<Value, String>>, String> {
        let items: Vec<Value> = serde_json::from_str(payload).map_err(|e| format!("vx.all: bad call list: {e}"))?;
        if items.len() > MAX_BATCH {
            return Err(format!("vx.all takes at most {MAX_BATCH} calls; got {}", items.len()));
        }
        let prepared: Vec<Result<(bool, String, Value), String>> = items
            .into_iter()
            .map(|item| {
                let (name, args) = match item {
                    Value::Array(mut v) if !v.is_empty() => {
                        let args = if v.len() > 1 { v.swap_remove(1) } else { json!({}) };
                        (v[0].as_str().map(str::to_string), args)
                    }
                    Value::Object(mut o) => (o.remove("op").and_then(|v| v.as_str().map(str::to_string)), Value::Object(o)),
                    _ => (None, Value::Null),
                };
                let name = name.ok_or("vx.all: each call must be [op, args] or {op, ...args}")?;
                Ok(match name.strip_prefix("json.") {
                    Some(op) => (true, op.to_string(), args),
                    None => (false, name, args),
                })
            })
            .collect();
        let parallel = prepared.iter().all(|p| p.as_ref().is_ok_and(|(json, op, a)| *json || is_read_only(op, a)));
        let mut out: Vec<Result<Value, String>> = Vec::with_capacity(prepared.len());
        if parallel && prepared.len() > 1 {
            for chunk in prepared.chunks(MAX_THREADS) {
                let part: Vec<Result<Value, String>> = std::thread::scope(|s| {
                    let handles: Vec<_> = chunk
                        .iter()
                        .flatten()
                        .map(|(json, op, a)| s.spawn(move || self.call_one(*json, op, a.clone())))
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("worker panicked".into()))).collect()
                });
                out.extend(part);
            }
        } else {
            let mut failed = false;
            for p in prepared {
                let r = match p {
                    _ if failed && !settled => Err("skipped: an earlier call in this vx.all failed".to_string()),
                    Ok((json, op, a)) => self.call_one(json, &op, a),
                    Err(e) => Err(e),
                };
                failed |= r.is_err();
                out.push(r);
            }
        }
        Ok(out)
    }

    fn log(&self, level: &str, text: &str) {
        let Ok(mut l) = self.logs.lock() else { return };
        if l.cut {
            return;
        }
        let line = match level {
            "warn" | "error" => format!("[{level}] {text}"),
            _ => text.to_string(),
        };
        if l.bytes + line.len() > MAX_LOG {
            l.cut = true;
            l.lines.push(format!("[console output truncated at {} KB]", MAX_LOG / 1024));
        } else {
            l.bytes += line.len() + 1;
            l.lines.push(line);
        }
    }

    fn interrupted(&self) -> bool {
        let elapsed = self.start.elapsed();
        let host = Duration::from_micros(self.host_us.load(Relaxed));
        let stop = if elapsed > Duration::from_millis(self.wall_ms.load(Relaxed)) {
            STOP_WALL
        } else if elapsed.saturating_sub(host) > self.cpu_limit {
            STOP_CPU
        } else {
            return false;
        };
        self.stop.store(stop, Relaxed);
        true
    }
}

/// `0<text>` for success, `1<message>` for an error: the prelude throws the latter.
fn envelope(r: Result<String, String>) -> String {
    match r {
        Ok(t) => format!("0{t}"),
        Err(e) => format!("1{e}"),
    }
}

/// Builds `vx` and `console` and installs them on the global object. The host bridge is passed in
/// as arguments, so it never exists as a global and scripts cannot reach (or replace) it.
const PRELUDE: &str = r#"(function (callText, callJson, callAll, logHost) {
'use strict';
const unwrap = (r) => { if (r.charCodeAt(0) === 49) throw new Error(r.slice(1)); return r.slice(1); };
const enc = (a) => JSON.stringify(a === undefined ? {} : a);
const vx = {};
const json = {};
for (const op of %OPS%) vx[op] = (a) => unwrap(callText(op, enc(a)));
for (const op of %JSON_OPS%) json[op] = (a) => JSON.parse(unwrap(callJson(op, enc(a))));
for (const op of ['release', 'run']) vx[op] = () => { throw new Error('vx.' + op + ' is not available in scripts'); };
const batch = (calls, settled) => {
  if (!Array.isArray(calls)) throw new TypeError('vx.all expects an array of [op, args] or {op, ...args}');
  return JSON.parse(unwrap(callAll(JSON.stringify(calls), settled)));
};
vx.all = (calls) => batch(calls, false).map((r) => { if (!r.ok) throw new Error(r.error); return r.value; });
vx.allSettled = (calls) => batch(calls, true);
// Parse `# file @rN` + `N|code` output (search/xref/view) into [{file, rev, line, text, role?, fn?}].
vx.hits = (t) => {
  let file = null, rev = 0; const out = [];
  for (const l of String(t).split('\n')) {
    let m = l.match(/^# (.+?) @r(\d+)/);
    if (m) { file = m[1]; rev = +m[2]; continue; }
    m = l.match(/^(\d+)(?:#\w+)?\|\s?(.*)$/);
    if (!m) continue;
    const h = { file, rev, line: +m[1], text: m[2] };
    const x = m[2].match(/^\[(\w+)(?: in (?:\w+ )?([^\s\]]+)(?: \(\d+\.\.\d+\))?)?\]\s?(.*)$/);
    if (x) { h.role = x[1]; h.fn = x[2] ?? null; h.text = x[3]; }
    out.push(h);
  }
  return out;
};
vx.json = Object.freeze(json);
const fmt = (v) => {
  if (typeof v === 'string') return v;
  if (v instanceof Error) return v.name + ': ' + v.message;
  const path = [];
  try {
    const s = JSON.stringify(v, function (k, x) {
      if (typeof x === 'bigint') return String(x) + 'n';
      if (typeof x === 'function') return '[Function ' + (x.name || 'anonymous') + ']';
      if (x !== null && typeof x === 'object') {
        while (path.length && path[path.length - 1] !== this) path.pop();
        if (path.includes(x)) return '[Circular]';
        path.push(x);
      }
      return x;
    });
    return s === undefined ? String(v) : s;
  } catch (e) { return String(v); }
};
const logger = (level) => (...xs) => { logHost(level, xs.map(fmt).join(' ')); };
const console = Object.freeze({ log: logger('log'), info: logger('info'), debug: logger('debug'), warn: logger('warn'), error: logger('error') });
Object.defineProperty(globalThis, 'vx', { value: Object.freeze(vx) });
Object.defineProperty(globalThis, 'console', { value: console });
})"#;

struct Outcome {
    /// `Some(text)` is the script's return value; `None` means it returned `undefined`.
    value: Result<Option<String>, String>,
    logs: String,
    calls: usize,
}

fn eval_opts(name: &str) -> EvalOptions {
    let mut o = EvalOptions::default();
    // Sloppy mode, so `x = 1` and friends behave as the model expects.
    o.strict = false;
    o.filename = Some(name.to_string());
    o
}

/// The exception as text: `Name: message` plus the stack frames that belong to the user's script.
fn describe(e: CaughtError<'_>) -> String {
    match e {
        CaughtError::Exception(ex) => {
            let name: String = ex.get("name").unwrap_or_else(|_| "Error".into());
            let msg = ex.message().unwrap_or_default();
            let stack: Vec<String> = ex
                .stack()
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.contains("vx-prelude") && !l.contains("<eval>"))
                .map(str::to_string)
                .collect();
            if stack.is_empty() {
                format!("{name}: {msg}")
            } else {
                format!("{name}: {msg}\n{}", stack.join("\n"))
            }
        }
        CaughtError::Value(v) => format!("uncaught {}", v.as_string().and_then(|s| s.to_string().ok()).unwrap_or_else(|| "value".into())),
        CaughtError::Error(e) => e.to_string(),
    }
}

fn exec(sh: Arc<Shared>, script: &str) -> Outcome {
    let value = exec_inner(&sh, script);
    let logs = sh.logs.lock().map(|l| l.lines.join("\n")).unwrap_or_default();
    let calls = sh.calls.load(Relaxed).min(MAX_CALLS);
    let value = value.map_err(|e| match sh.stop.load(Relaxed) {
        STOP_CPU => format!(
            "script timed out after {:.0}s of JavaScript execution (time inside vx calls does not count; raise `timeout` up to 120)",
            sh.cpu_limit.as_secs_f64()
        ),
        STOP_WALL => format!("script exceeded the {}s overall wall-clock limit", sh.wall_ms.load(Relaxed) / 1000),
        _ => e,
    });
    Outcome { value, logs, calls }
}

/// The four bridge functions handed to the prelude: text call, structured call, batch, console.
fn host_functions<'js>(ctx: &Ctx<'js>, sh: &Arc<Shared>) -> rquickjs::Result<[Function<'js>; 4]> {
    let (a, b, c, d) = (sh.clone(), sh.clone(), sh.clone(), sh.clone());
    Ok([
        Function::new(ctx.clone(), move |op: String, args: String| -> String {
            a.timed(|| envelope(parse_args(&args).and_then(|v| a.call_one(false, &op, v)).map(text_of)))
        })?,
        Function::new(ctx.clone(), move |op: String, args: String| -> String {
            b.timed(|| envelope(parse_args(&args).and_then(|v| b.call_one(true, &op, v)).map(|v| v.to_string())))
        })?,
        Function::new(ctx.clone(), move |calls: String, settled: bool| -> String {
            c.timed(|| {
                envelope(c.batch(&calls, settled).map(|rs| {
                    let list: Vec<Value> = rs
                        .into_iter()
                        .map(|r| match r {
                            Ok(v) => json!({ "ok": true, "value": v }),
                            Err(e) => json!({ "ok": false, "error": e }),
                        })
                        .collect();
                    Value::Array(list).to_string()
                }))
            })
        })?,
        Function::new(ctx.clone(), move |level: String, text: String| {
            d.log(&level, &text);
        })?,
    ])
}
fn exec_inner(sh: &Arc<Shared>, script: &str) -> Result<Option<String>, String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_memory_limit(HEAP_LIMIT);
    rt.set_max_stack_size(STACK_LIMIT);
    let watcher = sh.clone();
    rt.set_interrupt_handler(Some(Box::new(move || watcher.interrupted())));
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    ctx.with(|ctx: Ctx<'_>| -> Result<Option<String>, String> {
        let prelude = PRELUDE
            .replace("%OPS%", &serde_json::to_string(OPS).unwrap_or_default())
            .replace("%JSON_OPS%", &serde_json::to_string(JSON_OPS).unwrap_or_default());
        let init: Function = ctx
            .eval_with_options(prelude, eval_opts("vx-prelude"))
            .catch(&ctx)
            .map_err(describe)?;
        let [a, b, c, d] = host_functions(&ctx, sh).catch(&ctx).map_err(describe)?;
        init.call::<_, ()>((a, b, c, d)).catch(&ctx).map_err(describe)?;

        // No newline before the user's first line, so error line numbers are the script's own.
        let wrapped = format!("(async function(){{{script}\n}})()");
        let promise: Promise = ctx.eval_with_options(wrapped, eval_opts("script")).catch(&ctx).map_err(describe)?;
        let v: Js = match promise.finish::<Js>() {
            Ok(v) => v,
            Err(rquickjs::Error::WouldBlock) => {
                return Err("script is awaiting a promise that never resolves (only vx calls are asynchronous-safe)".into());
            }
            Err(e) => return Err(describe(Err::<(), _>(e).catch(&ctx).unwrap_err())),
        };
        if v.is_undefined() {
            return Ok(None);
        }
        if let Some(s) = v.as_string() {
            return s.to_string().map(Some).map_err(|e| e.to_string());
        }
        match ctx.json_stringify_replacer_space(v, Undefined, 1) {
            Ok(Some(s)) => s.to_string().map(Some).map_err(|e| e.to_string()),
            Ok(None) => Ok(None),
            Err(_) => Err("the returned value cannot be serialized (circular or unsupported); return plain data".into()),
        }
    })
}

fn parse_args(payload: &str) -> Result<Value, String> {
    serde_json::from_str(payload).map_err(|e| format!("arguments must be JSON-serializable: {e}"))
}

fn text_of(v: Value) -> String {
    match v {
        Value::String(s) => s,
        other => other.to_string(),
    }
}

/// Cut `s` to at most `max` bytes on a char boundary.
fn clip(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut n = max;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
    s
}

pub fn run(ws: &Path, a: &Value) -> Result<String, String> {
    run_capped(ws, a, code_intel::output_budget(), code_intel::is_mcp_mode())
}

/// [`run`] with the caller's final-output cap and MCP-ness made explicit.
fn run_capped(ws: &Path, a: &Value, cap: usize, mcp: bool) -> Result<String, String> {
    // Not trimmed: leading blank lines count, so error line numbers stay the script's own.
    let script = a
        .get("script")
        .or_else(|| a.get("code"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing `script`")?;
    if script.len() > MAX_SCRIPT {
        return Err(format!("script is {} bytes; the limit is {MAX_SCRIPT}", script.len()));
    }
    let timeout = a["timeout"].as_f64().unwrap_or(DEFAULT_TIMEOUT_SECS).clamp(1.0, 120.0);
    let cwd = str_of(a, &["cwd"]).map(str::to_string);
    let rollback = a["rollback_on_error"].as_bool().unwrap_or(false);
    let shared = Arc::new(Shared {
        ws: ws.to_path_buf(),
        cwd: cwd.clone(),
        read_only: a["read_only"].as_bool().unwrap_or(false),
        mcp,
        start: Instant::now(),
        cpu_limit: Duration::from_secs_f64(timeout),
        wall_ms: AtomicU64::new(((timeout * 3.0).max(60.0) * 1000.0) as u64),
        host_us: AtomicU64::new(0),
        calls: AtomicUsize::new(0),
        stop: AtomicU8::new(STOP_NONE),
        logs: Mutex::new(Logs::default()),
    });
    let undo_before = code_intel::undo_mark(ws);
    let script = script.to_string();
    let worker = shared.clone();
    // QuickJS measures its stack from where the runtime is created, so build and run it on one
    // thread of our own: it also keeps the caller's stack out of the picture.
    let outcome = std::thread::Builder::new()
        .stack_size(THREAD_STACK)
        .spawn(move || exec(worker, &script))
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "script interpreter panicked".to_string())?;
    let writes = code_intel::undo_since(ws, undo_before);
    let secs = shared.start.elapsed().as_secs_f64();
    let calls = outcome.calls;
    let footer_stats = |extra: &str| {
        let w = if writes > 0 { format!(", {writes} write(s)") } else { String::new() };
        format!("[run: {calls} vx call(s){w}, {secs:.2}s{extra}]")
    };
    match outcome.value {
        Ok(value) => {
            let mut body = outcome.logs;
            if let Some(v) = &value {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(v);
            }
            let footer = if value.is_none() && body.is_empty() {
                footer_stats("; returned undefined \u{2014} use `return` to return a value")
            } else {
                footer_stats("")
            };
            Ok(finish(body, &footer, cap))
        }
        Err(msg) => {
            let mut body = outcome.logs;
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("script error: {msg}"));
            if writes > 0 {
                if rollback {
                    match code_intel::undo_steps(ws, writes, cwd.as_deref().map(Path::new)) {
                        Ok(_) => body.push_str(&format!("\nRolled back {writes} write(s) committed before error.")),
                        Err(e) => body.push_str(&format!("\n\u{26a0} {writes} write(s) committed before error; rollback failed: {e}")),
                    }
                } else {
                    body.push_str(&format!("\n\u{26a0} {writes} write(s) committed before error (revert with undo {{steps: {writes}}})"));
                }
            }
            let footer = format!("[run: {calls} vx call(s) before the error, {secs:.2}s]");
            Err(finish(body, &footer, cap))
        }
    }
}

/// `body` capped so that body + notice + footer fit in `cap` bytes.
fn finish(body: String, footer: &str, cap: usize) -> String {
    let total = body.len();
    let room = cap.saturating_sub(footer.len() + 1);
    if total <= room {
        return if body.is_empty() { footer.to_string() } else { format!("{body}\n{footer}") };
    }
    let notice = format!("\n\u{2026} [output truncated: script produced {total} bytes, cap {cap}; filter or return less from the script]");
    let keep = room.saturating_sub(notice.len()).max(200);
    format!("{}{notice}\n{footer}", clip(body, keep))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Fresh workspace holding a file whose path contains a space plus a small tree around it.
    fn ws(tag: &str) -> PathBuf {
        let ws = std::env::temp_dir().join(format!("vx-run-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join("my dir")).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        put(
            &ws,
            "my dir/lib.rs",
            "pub fn target() -> i32 {\n    1\n}\n\npub fn caller() -> i32 {\n    target() + 1\n}\n\n#[test]\nfn caller_works() {\n    assert_eq!(caller(), 2);\n}\n",
        );
        put(&ws, "a.rs", "// TODO one\nfn a() {}\n");
        put(&ws, "b.rs", "fn b() {}\n// TODO two\n");
        put(&ws, "sub/inner.txt", "inner line\n");
        ws
    }

    fn put(ws: &Path, rel: &str, text: &str) {
        std::fs::write(ws.join(rel), text).unwrap();
    }

    fn read(ws: &Path, rel: &str) -> String {
        std::fs::read_to_string(ws.join(rel)).unwrap()
    }

    /// Run with a roomy final cap, outside MCP.
    fn go(ws: &Path, script: &str) -> Result<String, String> {
        run_capped(ws, &json!({ "script": script }), 100_000, false)
    }

    /// The script's value, parsed as JSON: everything but the trailing `[run: ...]` footer.
    fn data(out: Result<String, String>) -> Value {
        let out = out.unwrap_or_else(|e| panic!("script failed: {e}"));
        let body = out.rsplit_once('\n').map_or("", |(b, _)| b);
        serde_json::from_str(body).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
    }

    fn git(ws: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .current_dir(ws)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
    }

    #[test]
    fn search_filter_view_summarize_in_one_script() {
        let ws = ws("flow");
        let v = data(go(
            &ws,
            "const r = vx.json.search({query: 'TODO', path: '.', glob: '*.rs'});\n\
             const files = [...new Set(r.hits.map(h => h.file))].sort();\n\
             const first = vx.json.view({path: files[0], target: '1..2'});\n\
             return {n: r.hits.length, files, first: first.lines.map(l => l.text)};",
        ));
        assert_eq!(v["n"], 2);
        assert_eq!(v["files"], json!(["a.rs", "b.rs"]));
        assert_eq!(v["first"], json!(["// TODO one", "fn a() {}"]));
    }

    #[test]
    fn json_ops_return_structured_data_including_paths_with_spaces() {
        let ws = ws("json");
        git(&ws, &["init", "-q"]);
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "init"]);
        put(&ws, "my dir/lib.rs", &(read(&ws, "my dir/lib.rs") + "// changed\n"));
        let v = data(go(
            &ws,
            "const files = vx.json.search({query: 'target', files_only: true});\n\
             const hits = vx.json.search({query: 'fn target'});\n\
             const def = vx.json.xref({symbol: 'target', mode: 'def'});\n\
             const callers = vx.json.xref({symbol: 'target', mode: 'callers'});\n\
             const refs = vx.json.xref({symbol: 'target'});\n\
             const callees = vx.json.xref({symbol: 'caller', mode: 'callees'});\n\
             const impact = vx.json.xref({symbol: 'target', mode: 'impact'});\n\
             const outline = vx.json.outline({path: 'my dir/lib.rs'});\n\
             const map = vx.json.map({query: 'lib'});\n\
             const status = vx.json.git({action: 'status'});\n\
             const log = vx.json.git({action: 'log'});\n\
             const stat = vx.json.git({action: 'diff', stat: true});\n\
             const patch = vx.json.git({action: 'diff'});\n\
             return {files, hits, def, callers, refs, callees, impact, outline, map, status, log, stat, patch};",
        ));
        assert_eq!(v["files"]["files"][0]["file"], "my dir/lib.rs");
        assert_eq!(v["files"]["files"][0]["count"], 2);
        assert_eq!(v["hits"]["hits"][0]["file"], "my dir/lib.rs");
        assert_eq!(v["hits"]["hits"][0]["line"], 1);
        assert_eq!(v["hits"]["hits"][0]["text"], "pub fn target() -> i32 {");
        assert_eq!(v["hits"]["truncated"], false);

        let d = &v["def"]["defs"][0];
        assert_eq!((d["file"].as_str(), d["line"].as_u64(), d["end"].as_u64()), (Some("my dir/lib.rs"), Some(1), Some(3)));
        assert_eq!((d["kind"].as_str(), d["name"].as_str()), (Some("fn"), Some("target")));
        assert!(d["sig"].as_str().unwrap().contains("fn target"));

        let c = &v["callers"]["hits"];
        assert!(c.as_array().unwrap().iter().any(|h| h["role"] == "CALL" && h["fn"] == "caller" && h["file"] == "my dir/lib.rs" && h["line"] == 6));
        assert!(v["refs"]["hits"].as_array().unwrap().len() >= 1);
        assert!(v["callees"]["calls"].as_array().unwrap().iter().any(|x| x == "target"));
        assert!(v["callees"]["text"].as_str().unwrap().contains("Callees of"));
        assert!(v["impact"]["callers"].as_array().unwrap().iter().any(|x| x["fn"] == "caller"));
        assert!(v["impact"]["tests"].is_array());
        assert!(v["impact"]["text"].as_str().unwrap().contains("Impact analysis"));

        assert_eq!(v["outline"]["path"], "my dir/lib.rs");
        let names: Vec<&str> = v["outline"]["symbols"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
        assert!(names.contains(&"target") && names.contains(&"caller"), "{names:?}");
        let s0 = &v["outline"]["symbols"][0];
        assert_eq!((s0["start"].as_u64(), s0["end"].as_u64(), s0["depth"].as_u64()), (Some(1), Some(3), Some(0)));
        assert!(s0["container"].is_null() && s0["qualified"] == "target");

        let f = v["map"]["files"].as_array().unwrap();
        assert!(f.iter().any(|e| e["file"] == "my dir/lib.rs" && e["symbols"].as_array().unwrap().iter().any(|s| s == "target")));

        assert!(v["status"]["branch"].is_string());
        assert!(v["status"]["entries"].as_array().unwrap().iter().any(|e| e["path"] == "my dir/lib.rs" && e["status"] == "M"));
        assert_eq!(v["log"]["commits"][0]["subject"], "init");
        assert_eq!(v["stat"]["files"][0]["file"], "my dir/lib.rs");
        assert_eq!(v["stat"]["files"][0]["changes"], "+1 -0");
        assert!(v["patch"]["text"].as_str().unwrap().contains("changed"));
    }

    #[test]
    fn json_view_anchors_a_following_plain_line_edit() {
        let ws = ws("anchor");
        let out = go(
            &ws,
            "const v = vx.json.view({path: 'my dir/lib.rs', target: '1..3'});\n\
             const line = v.lines[0].line;\n\
             vx.edit({path: 'my dir/lib.rs', at: String(line), new_text: 'pub fn target() -> i32 { // edited'});\n\
             const again = vx.json.view({path: 'my dir/lib.rs', offset: 1, limit: 2});\n\
             return {before: v.rev, after: again.rev, text: again.lines[0].text, total: again.total_lines, end: again.end_line};",
        );
        let v = data(out);
        assert_eq!(v["text"], "pub fn target() -> i32 { // edited");
        assert!(v["after"].as_u64() > v["before"].as_u64());
        assert_eq!((v["total"].as_u64(), v["end"].as_u64()), (Some(12), Some(2)));
        assert!(read(&ws, "my dir/lib.rs").starts_with("pub fn target() -> i32 { // edited\n    1\n"));
    }

    #[test]
    fn hits_parses_real_search_and_xref_text_with_spaces_in_paths() {
        let ws = ws("hits");
        let v = data(go(
            &ws,
            "const s = vx.hits(vx.search({query: 'fn target', context: 0, path: 'my dir'}));\n\
             const x = vx.hits(vx.xref({symbol: 'target', mode: 'callers'}));\n\
             return {s, x};",
        ));
        assert_eq!(v["s"][0]["file"], "my dir/lib.rs");
        assert_eq!(v["s"][0]["line"], 1);
        assert_eq!(v["s"][0]["rev"], 0);
        let call = v["x"].as_array().unwrap().iter().find(|h| h["role"] == "CALL").expect("a CALL hit");
        assert_eq!((call["file"].as_str(), call["fn"].as_str(), call["line"].as_u64()), (Some("my dir/lib.rs"), Some("caller"), Some(6)));
        assert!(call["text"].as_str().unwrap().contains("target() + 1"));
    }

    #[test]
    fn all_runs_reads_in_order_and_writes_sequentially_and_settles_errors() {
        let ws = ws("all");
        for i in 0..12 {
            put(&ws, &format!("f{i}.txt"), &format!("file number {i}\n"));
        }
        // 12 reads (more than one 8-thread chunk): results keep input order.
        let calls: Vec<Value> = (0..12).map(|i| json!(["view", { "path": format!("f{i}.txt") }])).collect();
        let script = format!("const r = vx.all({}); return r.map(t => t.split('\\n')[1]);", Value::Array(calls));
        let v = data(go(&ws, &script));
        let want: Vec<Value> = (0..12).map(|i| json!(format!("1|file number {i}"))).collect();
        assert_eq!(v, Value::Array(want));

        // A batch with a write runs in order, so the view after the edit sees it.
        let v = data(go(
            &ws,
            "const r = vx.all([{op: 'edit', path: 'f0.txt', at: '1', new_text: 'rewritten'}, ['view', {path: 'f0.txt'}], ['json.view', {path: 'f0.txt'}]]);\n\
             return [r[1].split('\\n')[1], r[2].lines[0].text];",
        ));
        assert_eq!(v, json!(["1|rewritten", "rewritten"]));

        let v = data(go(
            &ws,
            "const r = vx.allSettled([['view', {path: 'missing.txt'}], ['json.search', {query: 'rewritten', files_only: true}], {op: 'nope'}]);\n\
             return [r[0].ok, r[0].error.includes('vx.view failed'), r[1].ok, r[1].value.files[0].file, r[2].ok, r[2].error.includes('not available')];",
        ));
        assert_eq!(v, json!([false, true, true, "f0.txt", false, true]));

        // `vx.all` throws on the first failure; later writes in the batch are skipped.
        let err = go(&ws, "vx.all([['view', {path: 'missing.txt'}], ['edit', {path: 'f1.txt', at: '1', new_text: 'nope'}]]);").unwrap_err();
        assert!(err.contains("vx.view failed"), "{err}");
        assert_eq!(read(&ws, "f1.txt"), "file number 1\n");

        let big: Vec<Value> = (0..33).map(|_| json!(["map", {}])).collect();
        let err = go(&ws, &format!("vx.all({});", Value::Array(big))).unwrap_err();
        assert!(err.contains("at most 32"), "{err}");
    }

    #[test]
    fn await_is_transparent_and_bare_strings_fill_the_main_parameter() {
        let ws = ws("await");
        let v = data(go(
            &ws,
            "const t = await vx.search('TODO one');\n\
             const j = await vx.json.search('TODO two');\n\
             const p = await Promise.all([vx.view({path: 'a.rs'}), vx.view('b.rs')]);\n\
             return [t.includes('# a.rs'), j.hits[0].file, p.length];",
        ));
        assert_eq!(v, json!([true, "b.rs", 2]));
    }

    #[test]
    fn errors_report_the_scripts_own_line_numbers() {
        let ws = ws("lines");
        let err = go(&ws, "const a = 1;\nconst b = 2;\nthrow new Error('boom at three');").unwrap_err();
        assert!(err.contains("boom at three") && err.contains("script:3"), "{err}");
        let err = go(&ws, "const a = 1;\n\nconst b = ;\n").unwrap_err();
        assert!(err.contains("SyntaxError") && err.contains("script:3"), "{err}");
        // A failing vx call is attributed to the user's line too, not the prelude.
        let err = go(&ws, "\n\nvx.view({path: 'missing.rs'});").unwrap_err();
        assert!(err.contains("vx.view failed") && err.contains("script:3") && !err.contains("vx-prelude"), "{err}");
    }

    #[test]
    fn console_is_captured_safely_and_capped() {
        let ws = ws("console");
        let out = go(
            &ws,
            "const o = {n: 1}; o.self = o; o.list = [o, 2n, () => 1];\n\
             console.log('circ', o); console.info('info'); console.warn('careful', [1, 'x']); console.error(new Error('bad'));\n\
             return 'done';",
        )
        .unwrap();
        assert!(out.contains("circ {\"n\":1,\"self\":\"[Circular]\",\"list\":[\"[Circular]\",\"2n\",\"[Function anonymous]\"]}"), "{out}");
        assert!(out.contains("\ninfo\n") && out.contains("[warn] careful [1,\"x\"]") && out.contains("[error] Error: bad"), "{out}");
        assert!(out.contains("\ndone\n[run: 0 vx call(s)"), "{out}");
        // 64 KB of log is the most that is kept; the rest is dropped with one note.
        let out = go(&ws, "for (let i = 0; i < 5000; i++) console.log('x'.repeat(100)); return 1;").unwrap();
        assert!(out.contains("[console output truncated at 64 KB]") && out.len() < 70_000, "{}", out.len());
    }

    #[test]
    fn undefined_result_gets_a_hint_and_logs_alone_do_not() {
        let ws = ws("hint");
        let out = go(&ws, "vx.map({});").unwrap();
        assert!(out.contains("returned undefined \u{2014} use `return` to return a value") && out.contains("1 vx call(s)"), "{out}");
        assert!(!go(&ws, "console.log('hi')").unwrap().contains("returned undefined"));
        assert!(go(&ws, "return null").unwrap().starts_with("null\n[run: 0 vx call(s)"));
    }

    #[test]
    fn writes_are_counted_reported_on_error_and_optionally_rolled_back() {
        let ws = ws("writes");
        let edits = "vx.edit({path: 'a.rs', old_text: '// TODO one', new_text: '// ONE'});\nvx.edit({path: 'b.rs', old_text: 'fn b() {}', new_text: 'fn bb() {}'});\n";
        let ok = go(&ws, &format!("{edits}return 'fine';")).unwrap();
        assert!(ok.contains("[run: 2 vx call(s), 2 write(s),"), "{ok}");
        // Undo it all again through the same journal the tools use.
        let undone = go(&ws, "return vx.undo({steps: 2});").unwrap();
        assert!(undone.contains("[run: 1 vx call(s),") && !undone.contains("write(s)"), "{undone}");
        assert_eq!(read(&ws, "a.rs"), "// TODO one\nfn a() {}\n");

        let err = go(&ws, &format!("{edits}throw new Error('late failure');")).unwrap_err();
        assert!(err.contains("late failure") && err.contains("2 write(s) committed before error (revert with undo {steps: 2})"), "{err}");
        assert_eq!(read(&ws, "a.rs"), "// ONE\nfn a() {}\n");
        code_intel::undo_steps(&ws, 2, None).unwrap();

        let err = run_capped(
            &ws,
            &json!({ "script": format!("{edits}throw new Error('late failure');"), "rollback_on_error": true }),
            100_000,
            false,
        )
        .unwrap_err();
        assert!(err.contains("Rolled back 2 write(s) committed before error.") && !err.contains("revert with"), "{err}");
        assert_eq!(read(&ws, "a.rs"), "// TODO one\nfn a() {}\n");
        assert_eq!(read(&ws, "b.rs"), "fn b() {}\n// TODO two\n");
    }

    #[test]
    fn read_only_blocks_every_write_and_the_unavailable_ops() {
        let ws = ws("ro");
        git(&ws, &["init", "-q"]);
        let before = (read(&ws, "a.rs"), read(&ws, "my dir/lib.rs"));
        let probes = [
            ("edit", "vx.edit({path: 'a.rs', at: '1', new_text: 'x'})"),
            ("apply", "vx.apply({patch: '*** Begin Patch\\n*** Add File: z.txt\\n+z\\n*** End Patch'})"),
            ("replace", "vx.replace({old: 'TODO', new: 'DONE', path: 'a.rs'})"),
            ("create", "vx.create({path: 'z.txt', content: 'z'})"),
            ("symbol", "vx.symbol({path: 'my dir/lib.rs', symbol: 'target', mode: 'delete'})"),
            ("undo", "vx.undo({})"),
            ("check", "vx.check({cmd: 'echo hi'})"),
            ("git", "vx.git({action: 'stash', subcommand: 'push'})"),
            ("ast", "vx.ast({pattern: 'fn $A() {}', rewrite: 'fn $A() { 1 }', lang: 'rust'})"),
        ];
        for (op, call) in probes {
            // Both the per-call flag and (below) the MCP server flag gate the op before it runs.
            let out = run_capped(&ws, &json!({ "script": format!("try {{ {call}; return 'ran'; }} catch (e) {{ return e.message; }}"), "read_only": true }), 100_000, false).unwrap();
            assert!(out.starts_with(&format!("vx.{op} is disabled in read-only mode")), "{op}: {out}");
        }
        let out = run_capped(&ws, &json!({ "script": "const r = []; for (const f of [() => vx.release({}), () => vx.run({script: '1'}), () => { throw new Error(vx.allSettled([['json.edit', {}]])[0].error); }, () => vx.json.git({action: 'stash', subcommand: 'push'})]) { try { f(); } catch (e) { r.push(e.message); } } return r;", "read_only": false }), 100_000, false).unwrap();
        assert!(out.contains("vx.release is not available in scripts") && out.contains("vx.run is not available in scripts"), "{out}");
        assert!(out.contains("vx.json.edit is not available") && out.contains("vx.json.git is read-only"), "{out}");
        // Reads (and read-only git/ast) keep working.
        let ok = run_capped(&ws, &json!({ "script": "return [vx.view('a.rs').length > 0, vx.json.search('TODO').hits.length, vx.git({action: 'stash', subcommand: 'list'}).length >= 0, vx.ast({pattern: 'fn $A() {}', lang: 'rust'}).length > 0];", "read_only": true }), 100_000, false);
        assert_eq!(data(ok), json!([true, 2, true, true]));
        assert_eq!(before, (read(&ws, "a.rs"), read(&ws, "my dir/lib.rs")));
        assert!(!ws.join("z.txt").exists());
    }

    #[test]
    fn sandbox_has_no_ambient_authority_and_vx_is_frozen() {
        let ws = ws("sandbox");
        let v = data(go(
            &ws,
            "return {\n\
               ambient: [typeof require, typeof process, typeof fetch, typeof fs, typeof os, typeof std, typeof Deno, typeof XMLHttpRequest, typeof WebAssembly, typeof setTimeout],\n\
               bridge: [typeof __vx, typeof __vx_json, typeof __vx_all, typeof __log, typeof globalThis.__vx],\n\
               frozen: [Object.isFrozen(vx), Object.isFrozen(vx.json), Object.isFrozen(console)],\n\
             };",
        ));
        assert!(v["ambient"].as_array().unwrap().iter().all(|t| t == "undefined"), "{v}");
        assert!(v["bridge"].as_array().unwrap().iter().all(|t| t == "undefined"), "{v}");
        assert_eq!(v["frozen"], json!([true, true, true]));
        let v = data(go(&ws, "vx.search = null; vx.json.view = null; console.log = null; globalThis.vx = 5; vx = 6; delete vx.map; return [typeof vx.search, typeof vx.json.view, typeof console.log, typeof vx, typeof vx.map];"));
        assert_eq!(v, json!(["function", "function", "function", "object", "function"]));
        // A dynamic import has nothing to load from.
        assert!(go(&ws, "const m = await import('fs'); return 1;").is_err());
    }

    #[test]
    fn runaway_scripts_are_stopped_cleanly() {
        let ws = ws("limits");
        let t = Instant::now();
        let err = run_capped(&ws, &json!({ "script": "while (true) {}", "timeout": 1 }), 9_500, true).unwrap_err();
        assert!(err.contains("timed out after 1s of JavaScript"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        // The same limit applies to a loop that is only busy after an await.
        let err = run_capped(&ws, &json!({ "script": "await vx.map({}); for (;;) {}", "timeout": 1 }), 9_500, true).unwrap_err();
        assert!(err.contains("timed out"), "{err}");

        let err = go(&ws, "const a = []; for (;;) a.push('x'.repeat(1 << 20));").unwrap_err();
        assert!(err.contains("out of memory"), "{err}");
        let err = go(&ws, "function f(n) { return f(n + 1) + 1; } f(0);").unwrap_err();
        assert!(err.contains("Maximum call stack size exceeded"), "{err}");

        let err = go(&ws, "for (let i = 0; i < 300; i++) vx.view('a.rs');").unwrap_err();
        assert!(err.contains("script exceeded 200 vx calls") && err.contains("[run: 200 vx call(s) before the error"), "{err}");
        let err = go(&ws, "return new Promise(() => {});").unwrap_err();
        assert!(err.contains("never resolves"), "{err}");
        let err = go(&ws, &"x".repeat(MAX_SCRIPT + 1)).unwrap_err();
        assert!(err.contains("limit"), "{err}");
        // A circular result is an error, not a crash.
        assert!(go(&ws, "const o = {}; o.o = o; return o;").unwrap_err().contains("cannot be serialized"));
    }

    #[test]
    fn working_budget_is_large_but_the_final_output_is_capped() {
        let ws = ws("budget");
        let big: String = (0..1500).map(|i| format!("line {i:04} {}\n", "x".repeat(20))).collect();
        put(&ws, "big.txt", &big);
        // Inside the script a 1500-line view arrives whole (>> the 9,500-byte MCP cap) ...
        let out = run_capped(
            &ws,
            &json!({ "script": "const t = vx.view({path: 'big.txt'}); const j = vx.json.view({path: 'big.txt'}); return {bytes: t.length, lines: t.split('\\n').length, jlines: j.lines.length, trunc: j.truncated, hit: vx.hits(t).length, pick: t.split('\\n').filter(l => l.includes('line 1234'))};" }),
            9_500,
            true,
        );
        let v = data(out);
        assert!(v["bytes"].as_u64().unwrap() > 30_000, "{v}");
        assert_eq!((v["jlines"].as_u64(), v["trunc"].as_bool()), (Some(1500), Some(false)), "{v}");
        assert_eq!(v["pick"].as_array().unwrap().len(), 1);
        // ... and filtering it down to <1 KB returns a tiny answer.
        let out = run_capped(&ws, &json!({ "script": "return vx.view({path: 'big.txt'}).split('\\n').filter(l => l.includes('line 0042'));" }), 9_500, true).unwrap();
        assert!(out.len() < 1_000, "{out}");
        // Returning the raw dump is cut to the caller's budget with a notice naming the real size.
        let out = run_capped(&ws, &json!({ "script": "return vx.view({path: 'big.txt'});" }), 9_500, true).unwrap();
        assert!(out.len() <= 9_500 && out.contains("output truncated: script produced") && out.contains("filter or return less"), "{} {}", out.len(), &out[out.len().saturating_sub(300)..]);
        assert!(out.trim_end().ends_with("s]") && out.contains("[run: 1 vx call(s)"), "{out}");
        // A single outside-script view is still the usual one screen.
        let plain = code_intel::run_op(&ws, "view", &json!({ "path": "big.txt" })).unwrap();
        assert!(plain.lines().count() < 600, "{}", plain.lines().count());
    }

    #[test]
    fn cwd_reaches_every_vx_call() {
        let ws = ws("cwd");
        let sub = ws.join("sub");
        let out = run_capped(
            &ws,
            &json!({ "script": "return [vx.view({path: 'inner.txt'}).includes('inner line'), vx.json.view({path: 'inner.txt'}).lines[0].text, vx.json.search({query: 'inner'}).hits[0].file, (await vx.all([['view', {path: 'inner.txt'}]]))[0].includes('inner')];", "cwd": sub.to_string_lossy() }),
            100_000,
            false,
        );
        assert_eq!(data(out), json!([true, "inner line", "sub/inner.txt", true]));
    }

    fn shared(ws: &Path, age_s: u64, host_s: u64) -> Shared {
        Shared {
            ws: ws.to_path_buf(),
            cwd: None,
            read_only: false,
            mcp: true,
            start: Instant::now() - Duration::from_secs(age_s),
            cpu_limit: Duration::from_secs(2),
            wall_ms: AtomicU64::new(60_000),
            host_us: AtomicU64::new(host_s * 1_000_000),
            calls: AtomicUsize::new(0),
            stop: AtomicU8::new(STOP_NONE),
            logs: Mutex::new(Logs::default()),
        }
    }

    #[test]
    fn js_clock_pauses_inside_vx_calls_and_check_lifts_the_wall_cap() {
        let ws = ws("clock");
        // 5s elapsed, 4s of it inside vx calls: only 1s of JS against a 2s limit.
        assert!(!shared(&ws, 5, 4).interrupted());
        let s = shared(&ws, 5, 2);
        assert!(s.interrupted() && s.stop.load(Relaxed) == STOP_CPU);
        // The overall wall clock counts everything, host calls included.
        let s = shared(&ws, 70, 69);
        assert!(s.interrupted() && s.stop.load(Relaxed) == STOP_WALL);
        // A script that runs `vx.check` may wait for builds: its wall cap goes up to 180s.
        let s = shared(&ws, 0, 0);
        assert_eq!(s.wall_ms.load(Relaxed), 60_000);
        s.call_one(false, "check", json!({ "cmd": "exit 0" })).unwrap();
        assert_eq!(s.wall_ms.load(Relaxed), CHECK_WALL_MS);
        // ... and the interrupt handler honours the new cap.
        let s = shared(&ws, 100, 99);
        s.wall_ms.store(CHECK_WALL_MS, Relaxed);
        assert!(!s.interrupted());
    }

    #[test]
    fn check_defaults_and_shorthand_helpers() {
        let mut a = json!({ "cmd": "cargo test" });
        check_defaults(&mut a);
        assert_eq!((a["wait"].as_u64(), a["timeout"].as_u64()), (Some(60), Some(900)));
        let mut b = json!({ "job": "chk-1", "wait": 5 });
        check_defaults(&mut b);
        assert_eq!((b["wait"].as_u64(), b.get("timeout")), (Some(5), None));
        assert_eq!(shorthand("search", json!("foo")), json!({ "query": "foo" }));
        assert_eq!(shorthand("xref", json!("foo")), json!({ "symbol": "foo" }));
        assert_eq!(shorthand("map", Value::Null), json!({}));
        assert_eq!(shorthand("view", json!({ "path": "a" })), json!({ "path": "a" }));
        assert!(is_read_only("ast", &json!({ "pattern": "x" })) && !is_read_only("ast", &json!({ "rewrite": "y" })));
        assert!(is_read_only("git", &json!({ "action": "stash", "subcommand": "list" })));
        assert!(!is_read_only("git", &json!({ "action": "stash", "subcommand": "pop" })));
        assert!(!is_read_only("check", &json!({})));
    }
}
