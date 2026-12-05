//! Build/test runner with deduplicated anchored diagnostics, rustc notes/labels, and failing test output.

use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use super::doc::{hl, Doc};
use super::journal;
use super::symbols::{dirty_files, enclosing_symbol, lang_for, qualified, symbols, Lang};
use super::util::{
    ignored_dir, is_mcp_mode, norm_slashes, output_budget, rel_of, resolve_existing,
    run_capture_into, shell_command, Capture, RunOut,
};

pub(crate) struct Diag {
    file: String,
    line: usize,
    col: usize,
    error: bool,
    code: String,
    msg: String,
    /// Primary span label (rustc: "expected `u32`, found `String`").
    label: String,
    /// help/note children, secondary span labels, tsc continuation lines.
    notes: Vec<String>,
    /// A fatal `error: ...` line the compiler/cargo printed with no location (linker failure, bad
    /// CLI argument). Only meaningful when the command failed: a passing run may print such lines.
    unlocated: bool,
}

fn strip_ansi(s: &str) -> String {
    lazy_re!(r"\x1b\[[0-9;?]*[ -/]*[@-~]").replace_all(s, "").to_string()
}

pub(crate) fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

fn detect_checks(ws: &Path) -> Vec<(String, String, String)> {
    let mut dirs: Vec<(String, PathBuf)> = vec![(String::new(), ws.to_path_buf())];
    if let Ok(rd) = std::fs::read_dir(ws) {
        let mut subs: Vec<_> = rd
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter(|e| !ignored_dir(&e.file_name().to_string_lossy()) && !e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        subs.sort_by_key(|e| e.file_name());
        for e in subs {
            dirs.push((format!("{}/", e.file_name().to_string_lossy()), e.path()));
        }
    }
    let mut out = Vec::new();
    if let Some((p, _)) = dirs.iter().find(|(_, d)| d.join("Cargo.toml").is_file()) {
        out.push((p.clone(), "cargo check --message-format=json".to_string(), "cargo check".to_string()));
    }
    if let Some((p, _)) = dirs.iter().find(|(_, d)| d.join("tsconfig.json").is_file()) {
        out.push((p.clone(), "npx --no-install tsc --noEmit --pretty false".to_string(), "tsc".to_string()));
    }
    if out.is_empty() {
        if let Some((p, _)) = dirs.iter().find(|(_, d)| d.join("go.mod").is_file()) {
            out.push((p.clone(), "go vet ./...".to_string(), "go vet".to_string()));
        }
    }
    if out.is_empty() {
        // A solution or project file: `dotnet build` also type-checks, which is what a check is for.
        let has_dotnet = |d: &Path| {
            std::fs::read_dir(d)
                .map(|rd| rd.flatten().any(|e| matches!(e.path().extension().and_then(|x| x.to_str()), Some("sln" | "slnx" | "csproj"))))
                .unwrap_or(false)
        };
        if let Some((p, _)) = dirs.iter().find(|(_, d)| has_dotnet(d)) {
            out.push((p.clone(), "dotnet build --nologo -v q".to_string(), "dotnet build".to_string()));
        }
    }
    out
}

/// Notes for a cargo JSON diagnostic: help/note children (with suggested code) and labels of
/// secondary spans, which is what makes rustc's human output actionable.
fn rustc_notes(m: &Value, primary_line: usize, prefix: &str) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(spans) = m["spans"].as_array() {
        for s in spans.iter().filter(|s| s["is_primary"].as_bool() != Some(true)) {
            if let Some(label) = s["label"].as_str().filter(|l| !l.trim().is_empty()) {
                let line = s["line_start"].as_u64().unwrap_or(0) as usize;
                let file = s["file_name"].as_str().unwrap_or("").replace('\\', "/");
                let at = if line == primary_line { String::new() } else { format!(" ({prefix}{file}:{line})") };
                notes.push(format!("note: {}{at}", clip(label, 140)));
            }
        }
    }
    if let Some(children) = m["children"].as_array() {
        for c in children {
            let level = c["level"].as_str().unwrap_or("note");
            let msg = c["message"].as_str().unwrap_or("").lines().next().unwrap_or("").trim().to_string();
            if msg.is_empty() {
                continue;
            }
            let sugg: Vec<String> = c["spans"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s["suggested_replacement"].as_str())
                        .map(|r| format!("`{}`", clip(r.lines().next().unwrap_or(""), 80)))
                        .collect()
                })
                .unwrap_or_default();
            let tail = if sugg.is_empty() { String::new() } else { format!(": {}", sugg.join(", ")) };
            notes.push(format!("{level}: {}{tail}", clip(&msg, 160)));
        }
    }
    notes.truncate(4);
    notes
}

/// An unlocated `error:` message worth reporting: not cargo's own "aborting" / "could not compile" /
/// "test failed" wrapper lines, which only restate that something above failed.
fn is_fatal_unlocated(msg: &str) -> bool {
    let m = msg.trim().to_ascii_lowercase();
    !(m.starts_with("aborting due to")
        || m.starts_with("could not compile")
        || m.starts_with("test failed")
        || m.starts_with("build failed")
        || m.contains("previous error")
        || m.contains("warning emitted")
        || m.contains("warnings emitted")
        || m.starts_with("process didn't exit successfully"))
}

pub(crate) fn parse_diags(raw: &str, prefix: &str) -> Vec<Diag> {
    let mut out: Vec<Diag> = Vec::new();
    let generic = lazy_re!(r"(?i)^(?P<f>[^\s:()][^:()]*?)(?:[:(](?P<l>\d+)(?:[:,](?P<c>\d+))?\)?):?\s*-?\s*(?P<sev>error|warning|fatal error)\b[:\s]*(?P<m>.*)$");
    let code_re = lazy_re!(r"^(?P<c>[A-Z]{1,4}\d{3,5})\b:?\s*(?P<m>.*)$");
    // rustc's human format (plain `cargo build` / `cargo test`): a header line, then `--> file:l:c`,
    // then a source snippet whose `^^^ label` line carries the explanation.
    let rustc_head = lazy_re!(r"^(?P<lvl>error|warning)(?:\[(?P<c>[A-Za-z0-9]+)\])?: (?P<m>.+)$");
    let rustc_arrow = lazy_re!(r"^\s*--> (?P<f>[^:\n]+):(?P<l>\d+):(?P<c>\d+)\s*$");
    let rustc_label = lazy_re!(r"^\s*(?:\d+\s*)?\|\s*[\s^~\-]*\^[\^~\-]*\s*(?P<t>.*)$");
    let mut pending: Option<(bool, String, String)> = None;
    let mut want_label = false;
    // tsc / gcc print a message's details on indented lines right after it.
    let mut continuing = false;
    for l in raw.lines() {
        let l = l.trim_end();
        if let Some(c) = rustc_head.captures(l) {
            continuing = false;
            want_label = false;
            if let Some(p) = pending.take() {
                push_unlocated(&mut out, p);
            }
            pending = Some((&c["lvl"] == "error", c.name("c").map_or(String::new(), |m| m.as_str().to_string()), c["m"].to_string()));
            continue;
        }
        if let Some((error, code, msg)) = pending.take() {
            if let Some(c) = rustc_arrow.captures(l) {
                out.push(Diag {
                    file: format!("{prefix}{}", c["f"].trim().replace('\\', "/").trim_start_matches("./")),
                    line: c["l"].parse().unwrap_or(0),
                    col: c["c"].parse().unwrap_or(0),
                    error,
                    code,
                    msg,
                    label: String::new(),
                    notes: Vec::new(),
                    unlocated: false,
                });
                want_label = true;
                continue;
            }
            // No location: keep a fatal `error:` (linker failure, `unexpected argument`) so it is not
            // lost, but not the generic wrappers cargo adds after the real diagnostics.
            push_unlocated(&mut out, (error, code, msg));
            want_label = false;
        }
        if want_label {
            if let Some(c) = rustc_label.captures(l) {
                if let Some(d) = out.last_mut() {
                    d.label = clip(c["t"].trim(), 140);
                }
                want_label = false;
                continue;
            }
        }
        if l.starts_with('{') {
            continuing = false;
            let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
            if v["reason"].as_str() != Some("compiler-message") {
                continue;
            }
            let m = &v["message"];
            let level = m["level"].as_str().unwrap_or("");
            if !matches!(level, "error" | "warning") {
                continue;
            }
            let msg = m["message"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string();
            if msg.starts_with("aborting due to") || (level == "warning" && msg.contains("generated") && msg.contains("warning")) {
                continue;
            }
            let span = m["spans"].as_array().and_then(|a| a.iter().find(|s| s["is_primary"].as_bool() == Some(true)));
            let (file, line, col, label) = match span {
                Some(s) => (
                    s["file_name"].as_str().unwrap_or("").replace('\\', "/"),
                    s["line_start"].as_u64().unwrap_or(0) as usize,
                    s["column_start"].as_u64().unwrap_or(0) as usize,
                    s["label"].as_str().unwrap_or("").to_string(),
                ),
                None => (String::new(), 0, 0, String::new()),
            };
            out.push(Diag {
                file: if file.is_empty() { file } else { format!("{prefix}{file}") },
                line,
                col,
                error: level == "error",
                code: m["code"]["code"].as_str().unwrap_or("").to_string(),
                msg,
                label: clip(&label, 140),
                notes: rustc_notes(m, line, prefix),
                unlocated: false,
            });
        } else if let Some(c) = generic.captures(l) {
            let mut msg = c["m"].trim().to_string();
            let mut code = String::new();
            if let Some(cc) = code_re.captures(&msg.clone()) {
                code = cc["c"].to_string();
                msg = cc["m"].to_string();
            }
            let file = c["f"].trim().replace('\\', "/");
            out.push(Diag {
                file: format!("{prefix}{}", file.trim_start_matches("./")),
                line: c["l"].parse().unwrap_or(0),
                col: c.name("c").and_then(|m| m.as_str().parse().ok()).unwrap_or(0),
                error: !c["sev"].to_lowercase().starts_with("warn"),
                code,
                msg,
                label: String::new(),
                notes: Vec::new(),
                unlocated: false,
            });
            continuing = true;
        } else if continuing && l.starts_with(char::is_whitespace) && !l.trim().is_empty() {
            if let Some(d) = out.last_mut() {
                if d.notes.len() < 4 {
                    d.notes.push(clip(l, 200));
                }
            }
        } else {
            continuing = false;
        }
    }
    if let Some(p) = pending.take() {
        push_unlocated(&mut out, p);
    }
    let mut seen = HashSet::new();
    out.retain(|d| seen.insert((d.file.clone(), d.line, d.msg.clone())));
    out
}

/// Keep a fatal `error:` that had no `-->` location (linker failure, `unexpected argument`) so it
/// is not lost; the generic wrapper lines cargo adds are skipped.
fn push_unlocated(out: &mut Vec<Diag>, (error, code, msg): (bool, String, String)) {
    if error && is_fatal_unlocated(&msg) {
        out.push(Diag {
            file: String::new(),
            line: 0,
            col: 0,
            error: true,
            code,
            msg,
            label: String::new(),
            notes: Vec::new(),
            unlocated: true,
        });
    }
}

fn render_list(ws: &Path, out: &mut String, list: &[&Diag], cap: usize, changed: &HashSet<String>) {
    // Cache parsed files & symbols per file so multiple diagnostics in one file parse only once.
    let mut file_cache: std::collections::HashMap<&str, Option<(Doc, Vec<super::symbols::Sym>)>> = std::collections::HashMap::new();
    for (i, d) in list.iter().take(cap).enumerate() {
        let loc = if d.file.is_empty() { "(no location)".to_string() } else { format!("{}:{}:{}", d.file, d.line, d.col) };
        let code = if d.code.is_empty() { String::new() } else { format!(" [{}]", d.code) };
        let dirty_tag = if !changed.is_empty() && changed.contains(&d.file) { " [changed]" } else { "" };

        let mut sym_ctx = String::new();
        let entry = if d.line > 0 && !d.file.is_empty() {
            file_cache.entry(d.file.as_str()).or_insert_with(|| {
                let text = std::fs::read_to_string(ws.join(&d.file)).ok()?;
                let syms = lang_for(&d.file)
                    .filter(|l| *l != Lang::Json)
                    .map(|l| symbols(l, &text))
                    .unwrap_or_default();
                Some((Doc::parse(&text), syms))
            })
        } else {
            &None
        };
        if let Some((doc, syms)) = entry.as_ref() {
            if let Some(s) = enclosing_symbol(syms, d.line.saturating_sub(1)) {
                sym_ctx = format!(" (in {} lines {}..{})", qualified(s), s.start + 1, s.end + 1);
            }
            out.push_str(&format!("{}. {loc}{code}{dirty_tag}{sym_ctx} {}\n", i + 1, d.msg));
            let n_lines = doc.lines.len();
            if n_lines > 0 {
                let lo = d.line.saturating_sub(2).max(1);
                let hi = (d.line + 2).min(n_lines);
                let mut rows0 = Vec::with_capacity(hi.saturating_sub(lo) + 1);
                for n in lo..=hi {
                    let mark = if n == d.line { ">" } else { " " };
                    out.push_str(&format!(" {mark} {}\n", hl(n, &doc.lines[n - 1])));
                    if n == d.line && !d.label.is_empty() {
                        out.push_str(&format!("     ^ {}\n", d.label));
                    }
                    rows0.push(n - 1);
                }
                let _ = journal::note_shown(&ws.join(&d.file), doc, &rows0);
            }
        } else {
            out.push_str(&format!("{}. {loc}{code}{dirty_tag} {}\n", i + 1, d.msg));
            if !d.label.is_empty() {
                out.push_str(&format!("     ^ {}\n", d.label));
            }
        }
        for n in &d.notes {
            out.push_str(&format!("   = {n}\n"));
        }
    }
    if list.len() > cap {
        out.push_str(&format!("…[{} more]\n", list.len() - cap));
    }
}

#[allow(dead_code)]
pub(crate) fn render_diags(ws: &Path, diags: &[Diag], label: &str, secs: f64, show_warnings: bool) -> String {
    render_diags_focused(ws, diags, label, secs, show_warnings, false)
}

fn render_diags_focused(
    ws: &Path,
    diags: &[Diag],
    label: &str,
    secs: f64,
    show_warnings: bool,
    focus_changed: bool,
) -> String {
    let mut changed: HashSet<String> = journal::touched_files(ws);
    if focus_changed || !changed.is_empty() {
        changed.extend(dirty_files(ws));
    }
    let mut errors: Vec<&Diag> = diags.iter().filter(|d| d.error).collect();
    let mut warns: Vec<&Diag> = diags.iter().filter(|d| !d.error).collect();
    // Prioritize diagnostics in recently edited / git-dirty files ahead of pre-existing errors.
    if !changed.is_empty() {
        errors.sort_by_key(|d| !changed.contains(&d.file));
        warns.sort_by_key(|d| !changed.contains(&d.file));
    }
    let files: HashSet<&str> = errors.iter().map(|d| d.file.as_str()).filter(|f| !f.is_empty()).collect();
    let changed_errs = errors.iter().filter(|d| changed.contains(&d.file)).count();
    let focus_note = if focus_changed && changed_errs > 0 && changed_errs < errors.len() {
        format!(", {changed_errs} in changed files listed first")
    } else {
        String::new()
    };
    let mut out = format!(
        "✖ {} error(s){} in {} file(s){focus_note} ({label}, {secs:.1}s):\n",
        errors.len(),
        if warns.is_empty() { String::new() } else { format!(", {} warning(s)", warns.len()) },
        files.len()
    );
    if focus_changed && changed_errs == 0 && !errors.is_empty() {
        out.push_str(&format!(
            "(0 errors in changed files; showing {} error(s) in untouched files)\n",
            errors.len()
        ));
    }
    let shown_errors: Vec<&Diag> = if focus_changed && changed_errs > 0 {
        errors.iter().copied().filter(|d| changed.contains(&d.file)).collect()
    } else {
        errors.clone()
    };
    render_list(ws, &mut out, &shown_errors, 15, &changed);
    if focus_changed && changed_errs > 0 && changed_errs < errors.len() {
        out.push_str(&format!(
            "…[{} pre-existing error(s) in untouched files omitted; omit `focus` to list all]\n",
            errors.len() - changed_errs
        ));
    }
    if show_warnings && !warns.is_empty() {
        out.push_str("warnings:\n");
        render_list(ws, &mut out, &warns, 15, &changed);
    }
    out
}

fn progress_line(t: &str) -> bool {
    lazy_re!(r"^\s*(Compiling|Downloading|Downloaded|Blocking|Fresh|Updating|Locking|Checking|Finished|Running|Doc-tests|running \d+ tests?|\.+$|test .* \.\.\. ok$|test .* \.\.\. ignored$)").is_match(t)
}

/// Failure output without the noise: cargo-test panic blocks and summaries when present,
/// otherwise lines that look like failures (with a little context), otherwise the tail.
pub(crate) fn compress_plain(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    // Long lines that repeat (per-crate build-script warnings, env dumps) are shown once with a
    // count; crate names/versions are ignored when comparing so `warning: foo@1.0: X` and
    // `warning: bar@2.0: X` collapse.
    let mut reps: Vec<usize> = Vec::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let prefix_re = lazy_re!(r"^(?:cargo:warning=|warning: [\w.\-]+@[\w.+\-]+: )");
    for l in raw.lines() {
        let t = l.trim_end();
        if t.trim().is_empty() || progress_line(t) || lines.last() == Some(&t) || t.contains("run with `RUST_BACKTRACE=1`") {
            continue;
        }
        if t.trim().chars().count() >= 24 {
            let key = prefix_re.replace(t.trim(), "").into_owned();
            if let Some(&idx) = seen.get(&key) {
                reps[idx] += 1;
                continue;
            }
            seen.insert(key, lines.len());
        }
        lines.push(t);
        reps.push(1);
    }
    let fail_re = lazy_re!(r"(?i)(\bfail|\berror\b|panicked|assert|expected|received|\bleft\b|\bright\b|exception|traceback|✕|×|FAILED|test result:)");
    let mut keep = vec![false; lines.len()];
    let mut any = false;
    // cargo test: keep each `---- name stdout ----` block whole.
    let mut in_block = false;
    for (i, l) in lines.iter().enumerate() {
        if l.starts_with("---- ") && l.ends_with(" ----") {
            in_block = true;
        } else if *l == "failures:" || l.starts_with("test result:") {
            in_block = false;
        }
        // A `warning:` header (or its snippet) merely mentioning "expected"/"error" isn't a failure.
        let warn_header = l.starts_with("warning");
        if in_block || (!warn_header && fail_re.is_match(l)) {
            keep[i] = true;
            any = true;
            if !in_block {
                // A compiler error's snippet and `^^^ label` follow it; other hits need less.
                let ctx = if l.starts_with("error") { 5 } else { 2 };
                for k in keep.iter_mut().skip(i + 1).take(ctx) {
                    *k = true;
                }
            }
        }
    }
    let fmt = |i: usize| if reps[i] > 1 { format!("{}  (×{})", lines[i], reps[i]) } else { lines[i].to_string() };
    let picked: Vec<String> = (0..lines.len()).filter(|&i| !any || keep[i]).map(fmt).collect();
    let n = picked.len();
    // Root causes are at the top, summaries at the bottom: keep both ends, drop the middle.
    let out = if n > 60 {
        format!(
            "{}\n…[{} lines omitted]\n{}",
            picked[..20].join("\n"),
            n - 60,
            picked[n - 40..].join("\n")
        )
    } else {
        picked.join("\n")
    };
    out.chars().take(6000).collect()
}

/// Name of the program a shell reported as missing (PowerShell, cmd.exe and POSIX sh wordings).
fn missing_program(raw: &str) -> Option<String> {
    let clean = |s: &str| {
        let s = s.trim().trim_matches(|c| c == '\'' || c == '"' || c == '`');
        (!s.is_empty() && s.len() <= 60 && !s.contains(char::is_whitespace)).then(|| s.to_string())
    };
    for line in raw.lines() {
        let line = line.trim();
        // PowerShell: "The term 'npx' is not recognized as ..."
        if let Some(rest) = line.split("The term '").nth(1) {
            if let Some(name) = rest.split('\'').next().and_then(clean) {
                return Some(name);
            }
        }
        // PowerShell: "+ CategoryInfo : ObjectNotFound: (npx:String) [], ..."
        if let Some(rest) = line.split("ObjectNotFound: (").nth(1) {
            if let Some(name) = rest.split(':').next().and_then(clean) {
                return Some(name);
            }
        }
        // cmd.exe: "'npx' is not recognized as an internal or external command"
        if let Some(head) = line.split(" is not recognized as an internal").next().filter(|h| h.len() < line.len()) {
            if let Some(name) = clean(head) {
                return Some(name);
            }
        }
        // sh: "npx: command not found" / "sh: 1: npx: not found"
        for tail in [": command not found", ": not found"] {
            if let Some(head) = line.strip_suffix(tail) {
                if let Some(name) = head.rsplit(':').next().and_then(clean) {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Environment problems that look like code failures: said first, so tail-trimming can't hide them.
pub(crate) fn env_hint(raw: &str) -> Option<String> {
    let l = raw.to_ascii_lowercase();
    if (l.contains("cl.exe") || l.contains("link.exe")) && (l.contains("not found") || l.contains("not be found")) {
        return Some("hint: MSVC build tools are not on PATH for this shell (environment problem, not a code error). vx loads Visual Studio's environment automatically when it finds an install; none was found or loading failed. Install the 'Desktop development with C++' workload, set VX_VCVARS to the full path of vcvars64.bat, or run from a VS Developer shell (repo: msvc-env.ps1, Enter-MsvcEnv), then retry.".into());
    }
    let ps_missing = l.contains("commandnotfoundexception") || l.contains("is not recognized as the name of a cmdlet");
    if ps_missing || l.contains("command not found") || l.contains("is not recognized as an internal or external command") || l.contains("program not found") {
        let what = missing_program(raw).map(|p| format!("`{p}`")).unwrap_or_else(|| "a required program".into());
        return Some(format!(
            "hint: {what} was not found on PATH (environment problem, not a code error). vx runs commands in a non-interactive shell with the app's PATH, so tools set up only by a shell profile (nvm, fnm, volta, conda) are invisible: add its folder to the system PATH, or call it by absolute path."
        ));
    }
    if l.contains("os error 32") || l.contains("lnk1104") || l.contains("being used by another process") || l.contains("text file busy") {
        return Some("hint: a file is locked by a running process, likely the app or a previous build (environment problem, not a code error). Stop that process, or use a check that doesn't relink (e.g. `cargo check`).".into());
    }
    if l.contains("eaddrinuse") || l.contains("os error 10048") || l.contains("address already in use") {
        return Some("hint: a TCP port is already in use by another process (environment problem, not a code error).".into());
    }
    if l.contains("failed to download") || l.contains("enotfound") || l.contains("could not resolve host") || l.contains("unable to update registry") || l.contains("network is unreachable") {
        return Some("hint: the network or package registry is unreachable (environment problem, not a code error). Retry, or run offline if dependencies are already cached.".into());
    }
    if l.contains("eperm") || l.contains("eacces") || l.contains("access is denied") || l.contains("permission denied") {
        return Some("hint: a permission error blocked the command (environment problem, not a code error). Check file ownership and that no process holds the file.".into());
    }
    None
}

/// Command-line mistakes that look like code failures. Needs the command that was run, which
/// `env_hint` (output only) does not see.
pub(crate) fn cmd_hint(cmd: &str, raw: &str) -> Option<String> {
    let words: Vec<&str> = cmd.split_whitespace().collect();
    let runs_cargo_test = words.windows(2).any(|w| w[0].trim_end_matches(".exe").ends_with("cargo") && w[1] == "test");
    if runs_cargo_test && raw.contains("unexpected argument") && (raw.contains("Usage:") || raw.contains("cargo test")) {
        return Some(
            "hint: cargo test accepts only one positional filter; pass multiple filters after `--`, e.g. `cargo test -- filter1 filter2`"
                .into(),
        );
    }
    None
}

/// What a passing custom command printed, so a silent pass is stated rather than implied.
fn quiet_note(raw: &str) -> String {
    let out: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.starts_with('{') && !progress_line(t))
        .collect();
    match out.last() {
        None => ", exit 0, no output".to_string(),
        Some(last) => format!(", exit 0, {} output line(s), last: {}", out.len(), clip(last, 80)),
    }
}

/// cargo test / libtest summaries, e.g. "45 passed, 2 ignored".
pub(crate) fn test_summary(raw: &str) -> Option<String> {
    let re = lazy_re!(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored");
    let (mut p, mut f, mut ig, mut any) = (0u64, 0u64, 0u64, false);
    for c in re.captures_iter(raw) {
        any = true;
        p += c[1].parse::<u64>().unwrap_or(0);
        f += c[2].parse::<u64>().unwrap_or(0);
        ig += c[3].parse::<u64>().unwrap_or(0);
    }
    if any && p == 0 && f == 0 {
        return Some("0 tests ran ⚠ (check the test name/filter)".to_string());
    }
    if !any && lazy_re!(r"(?i)no tests (ran|found|collected)|collected 0 items|Tests:\s+0 total").is_match(raw) {
        return Some("0 tests ran ⚠ (check the test name/filter)".to_string());
    }
    if !any {
        return js_test_summary(raw);
    }
    any.then(|| format!("{p} passed, {f} failed{}", if ig > 0 { format!(", {ig} ignored") } else { String::new() }))
}

/// `node --test` (`# pass 5` / `ℹ pass 5`), vitest (`Tests  1 failed | 4 passed (5)`) and jest
/// (`Tests:  1 failed, 4 passed, 5 total`) summaries.
fn js_test_summary(raw: &str) -> Option<String> {
    let count = |line: &str, word: &str| -> u64 {
        let re = regex::Regex::new(&format!(r"(\d+) {word}\b")).ok();
        re.and_then(|r| r.captures(line)).and_then(|c| c[1].parse().ok()).unwrap_or(0)
    };
    let fmt = |p: u64, f: u64, s: u64| -> String {
        if p == 0 && f == 0 {
            return "0 tests ran ⚠ (check the test name/filter)".to_string();
        }
        format!("{p} passed, {f} failed{}", if s > 0 { format!(", {s} ignored") } else { String::new() })
    };
    // node:test: TAP (`# pass 3`) or the spec reporter's trailer (`ℹ pass 3`).
    let node = lazy_re!(r"(?m)^\s*(?:#|ℹ)\s+(pass|fail|skipped|todo|cancelled)\s+(\d+)\s*$");
    let (mut p, mut f, mut s, mut seen) = (0u64, 0u64, 0u64, false);
    for c in node.captures_iter(raw) {
        let n: u64 = c[2].parse().unwrap_or(0);
        seen = true;
        match &c[1] {
            "pass" => p = n,
            "fail" | "cancelled" => f += n,
            _ => s += n,
        }
    }
    if seen {
        return Some(fmt(p, f, s));
    }
    // vitest / jest: the one line that starts with `Tests`.
    let line = raw.lines().map(str::trim).find(|l| {
        lazy_re!(r"^Tests:?\s+\d+ \w+").is_match(l)
    })?;
    Some(fmt(count(line, "passed"), count(line, "failed"), count(line, "skipped") + count(line, "todo")))
}

/// Unfiltered output for `--raw`: cargo JSON lines are replaced by rustc's rendered text.
fn raw_view(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for l in raw.lines() {
        if l.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(l) {
                if let Some(r) = v["message"]["rendered"].as_str() {
                    out.push(r.trim_end().to_string());
                }
                continue;
            }
        }
        if !l.trim().is_empty() {
            out.push(l.trim_end().to_string());
        }
    }
    let text = out.join("\n");
    let lines: Vec<&str> = text.lines().collect();
    let n = lines.len();
    let mut s = lines[n.saturating_sub(200)..].join("\n");
    if n > 200 {
        s = format!("…[{} earlier lines]\n{s}", n - 200);
    }
    s.chars().take(20_000).collect()
}

#[derive(Default, Clone)]
pub struct CheckOpts {
    pub raw: bool,
    pub warnings: bool,
    /// Folder to run in (workspace-relative; unique suffixes like `frontend` auto-resolve).
    pub dir: Option<String>,
    /// The caller's working directory (CLI): a custom command runs there when no `dir` is given.
    pub cwd: Option<PathBuf>,
    /// Seconds to wait before parking a still-running check as a background job (MCP). `None` blocks.
    pub wait: Option<u64>,
    /// Id of a parked job to resume waiting on (or cancel).
    pub job: Option<String>,
    /// Background job management: `"list"` or `"cancel"`.
    pub action: Option<String>,
    /// `"changed"` prioritizes/focuses diagnostics in files modified in this session or git-dirty.
    pub focus: Option<String>,
    /// File path or symbol name: auto-select and run only tests covering it.
    pub test_for: Option<String>,
}

/// Manifest(s) that mark the project root a command's program works from.
fn manifests_for(cmd: &str) -> &'static [&'static str] {
    let prog = cmd
        .split_whitespace()
        .find(|t| !t.contains('='))
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let prog = prog.trim_end_matches(".exe").trim_end_matches(".cmd");
    match prog {
        "npm" | "npx" | "pnpm" | "pnpx" | "yarn" | "bun" | "bunx" | "node" | "tsc" | "vite" | "vitest" | "jest"
        | "eslint" | "prettier" | "next" | "deno" => &["package.json"],
        "cargo" => &["Cargo.toml"],
        "go" => &["go.mod"],
        "python" | "python3" | "py" | "pytest" | "uv" | "poetry" | "ruff" | "mypy" => {
            &["pyproject.toml", "setup.py", "requirements.txt"]
        }
        "mvn" => &["pom.xml"],
        "gradle" | "gradlew" => &["build.gradle", "build.gradle.kts"],
        "make" => &["Makefile"],
        _ => &[],
    }
}

/// A custom command with no `dir`: when its project manifest isn't at the workspace root but sits
/// in exactly one top-level folder (monorepo), run it there. Commands that pick their own folder
/// (`--prefix`, `--manifest-path`, `-C`, `cd ...`) are left alone.
pub(crate) fn infer_dir(ws: &Path, cmd: &str) -> Option<String> {
    let picks_own = [" --prefix", " --manifest-path", " -C ", " --cwd", " --dir ", "cd "]
        .iter()
        .any(|f| format!(" {cmd}").contains(f));
    let manifests = manifests_for(cmd);
    if picks_own || manifests.is_empty() || manifests.iter().any(|m| ws.join(m).is_file()) {
        return None;
    }
    let mut hits: Vec<String> = std::fs::read_dir(ws)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.') && !ignored_dir(n))
        .filter(|n| manifests.iter().any(|m| ws.join(n).join(m).is_file()))
        .collect();
    hits.sort();
    (hits.len() == 1).then(|| format!("{}/", hits[0]))
}

/// Workspace-relative folder prefix (`""` for the root, else `sub/dir/`) for a check run.
fn dir_prefix(ws: &Path, full: &Path) -> String {
    match rel_of(ws, full).as_str() {
        "." | "" => String::new(),
        r => format!("{}/", r.trim_end_matches('/')),
    }
}

/// True when a `check` report contains a failure (used for the `vx` exit code).
#[allow(dead_code)]
pub fn check_failed(report: &str) -> bool {
    report.lines().any(|l| l.starts_with('✖'))
}

/// Label for a user-supplied command: the full command line, shortened so long ones stay readable.
fn short_label(cmd: &str) -> String {
    let one_line = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= 60 {
        one_line
    } else {
        format!("{}…", one_line.chars().take(59).collect::<String>())
    }
}

type Job = (String, String, String); // (folder prefix, command line, label)

/// A running (or just-finished) check: its worker thread reports through `rx`.
struct Running {
    rx: mpsc::Receiver<Result<RunOut, String>>,
    cap: Capture,
    job: Job,
    started: Instant,
    /// Set by the worker just before it sends its result: lets `list` tell a finished job from a
    /// running one without consuming the buffered result.
    done: Arc<AtomicBool>,
}

/// A check promoted to the background after its `wait` window, plus the jobs still queued behind it.
struct Suspended {
    run: Running,
    queue: VecDeque<Job>,
    custom_cmd: bool,
    timeout_secs: u64,
    /// The original call's report options, kept so polling the job keeps them unless overridden.
    raw: bool,
    warnings: bool,
    focus: Option<String>,
}

static SUSPENDED: Mutex<Vec<(String, Suspended)>> = Mutex::new(Vec::new());
static NEXT_JOB: AtomicUsize = AtomicUsize::new(1);
/// Default wait for a `job` poll when the caller gives none.
const POLL_WAIT_SECS: u64 = 60;

fn start_job(ws: &Path, job: Job, timeout_secs: u64) -> Running {
    let mut c = shell_command(&job.1);
    c.current_dir(if job.0.is_empty() { ws.to_path_buf() } else { ws.join(job.0.trim_end_matches('/')) });
    let cap = Capture::default();
    let (tx, rx) = mpsc::channel();
    let (cap2, dur) = (cap.clone(), Duration::from_secs(timeout_secs.max(5)));
    let done = Arc::new(AtomicBool::new(false));
    let done2 = done.clone();
    std::thread::spawn(move || {
        let res = run_capture_into(c, dur, cap2);
        done2.store(true, Ordering::Release);
        let _ = tx.send(res);
    });
    Running { rx, cap, job, started: Instant::now(), done }
}

#[cfg(test)]
pub(crate) fn wants_output_for_test(cmd: &str) -> bool {
    wants_output(cmd)
}

/// Commands whose point is the output they print even when they pass.
fn wants_output(cmd: &str) -> bool {
    lazy_re!(r"(?:^|\s)(?:--nocapture|--show-output|--no-capture|-rP|-s|bench|--bench|benchmark)(?:\s|$)").is_match(cmd)
}

/// Stdout of a passing run without build/test-harness boilerplate, capped, one block under the `✔` line.
fn passing_output(stdout: &str) -> String {
    const MAX: usize = 60;
    let lines: Vec<String> = strip_ansi(stdout)
        .lines()
        .map(str::trim_end)
        .filter(|t| !t.trim().is_empty() && !t.starts_with('{') && !progress_line(t) && !t.starts_with("test result:"))
        .map(|t| clip(t, 200))
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for l in lines.iter().take(MAX) {
        out.push_str(&format!("  {l}\n"));
    }
    if lines.len() > MAX {
        out.push_str(&format!("  …[{} more lines; --raw shows everything]\n", lines.len() - MAX));
    }
    out
}

/// Append the report for one finished job.
fn render_job(
    ws: &Path,
    report: &mut String,
    out: RunOut,
    (prefix, cmd_line, label): &Job,
    custom_cmd: bool,
    timeout_secs: u64,
    opts: &CheckOpts,
) {
    let raw = strip_ansi(&format!("{}\n{}", out.stdout, out.stderr));
    if out.timed_out {
        report.push_str(&format!("✖ {label}: timed out after {timeout_secs}s (raise with --timeout S)\n"));
        return;
    }
    if opts.raw {
        let mark = if out.code == 0 { "✔" } else { "✖" };
        report.push_str(&format!("{mark} {label} exit {} ({:.1}s):\n{}\n", out.code, out.secs, raw_view(&raw)));
        return;
    }
    let mut diags = parse_diags(&raw, prefix);
    if out.code == 0 {
        // A passing run may print `error: ...` lines (test output, expected failures).
        diags.retain(|d| !d.unlocated);
    }
    let errors = diags.iter().filter(|d| d.error).count();
    let warns = diags.len() - errors;
    let tests = test_summary(&raw).map(|t| format!(", tests: {t}")).unwrap_or_default();
    let focus_changed = opts.focus.as_deref().is_some_and(|f| f.eq_ignore_ascii_case("changed"));
    if out.code == 0 && errors == 0 {
        let quiet = if custom_cmd && diags.is_empty() && tests.is_empty() { quiet_note(&raw) } else { String::new() };
        report.push_str(&format!(
            "✔ {label} ok ({:.1}s{tests}{quiet}){}\n",
            out.secs,
            if warns > 0 { format!(", {warns} warning(s){}", if opts.warnings { ":" } else { " (list: --warnings)" }) } else { String::new() }
        ));
        if opts.warnings && warns > 0 {
            let mut changed = journal::touched_files(ws);
            if focus_changed || !changed.is_empty() {
                changed.extend(dirty_files(ws));
            }
            let mut w: Vec<&Diag> = diags.iter().filter(|d| !d.error).collect();
            if !changed.is_empty() {
                w.sort_by_key(|d| !changed.contains(&d.file));
            }
            render_list(ws, report, &w, 15, &changed);
        }
        // The caller asked to see the program's own output (`--nocapture`, benches, ...): keep it.
        if wants_output(cmd_line) {
            report.push_str(&passing_output(&out.stdout));
        }
    } else if errors > 0 {
        let mut rendered = render_diags_focused(ws, &diags, label, out.secs, opts.warnings, focus_changed);
        // Environment / command-line problems (`link.exe` missing, `cargo test a b`) name the real
        // cause; say it right under the header, before the diagnostics.
        let env = if diags.iter().any(|d| d.unlocated) { env_hint(&raw) } else { None };
        if let Some(h) = [env, cmd_hint(cmd_line, &raw)].into_iter().flatten().next() {
            let at = rendered.find('\n').map_or(rendered.len(), |i| i + 1);
            rendered.insert_str(at, &format!("{h}\n"));
        }
        report.push_str(&rendered);
    } else {
        let tail = compress_plain(&raw);
        let tail = if tail.trim().is_empty() { "(no output)".to_string() } else { tail };
        let hint = [env_hint(&raw), cmd_hint(cmd_line, &raw)]
            .into_iter()
            .flatten()
            .map(|h| format!("{h}\n"))
            .collect::<String>();
        report.push_str(&format!("✖ {label} failed (exit {}, {:.1}s{tests}):\n{hint}{}\n", out.code, out.secs, tail));
    }
}

/// Run queued jobs in order. With a `wait` window, a job still running when it closes is parked
/// (not killed) and a `⏳ … job` line tells the caller how to poll it.
fn drive(
    ws: &Path,
    mut queue: VecDeque<Job>,
    mut report: String,
    custom_cmd: bool,
    timeout_secs: u64,
    opts: &CheckOpts,
    mut resumed: Option<Running>,
) -> Result<String, String> {
    loop {
        let run = match resumed.take() {
            Some(r) => r,
            None => match queue.pop_front() {
                Some(job) => start_job(ws, job, timeout_secs),
                None => break,
            },
        };
        let got = match opts.wait {
            Some(w) => run.rx.recv_timeout(Duration::from_secs(w)),
            None => run.rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match got {
            Ok(Ok(out)) => render_job(ws, &mut report, out, &run.job, custom_cmd, timeout_secs, opts),
            Ok(Err(e)) => report.push_str(&format!("✖ {}: failed to start: {e}\n", run.job.2)),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                report.push_str(&format!("✖ {}: runner stopped unexpectedly\n", run.job.2));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let id = format!("chk-{}", NEXT_JOB.fetch_add(1, Ordering::Relaxed));
                let latest = run.cap.last_line().map(|l| format!("; latest: {}", clip(&l, 100))).unwrap_or_default();
                report.push_str(&format!(
                    "⏳ {} still running after {:.0}s (job {id}{latest}). Poll with check {{\"job\":\"{id}\"}} (waits up to {}s more); it is killed at {timeout_secs}s total.\n",
                    run.job.2,
                    run.started.elapsed().as_secs_f64(),
                    opts.wait.unwrap_or(POLL_WAIT_SECS),
                ));
                let mut all = SUSPENDED.lock().unwrap_or_else(|e| e.into_inner());
                if all.len() >= 8 {
                    // Nobody can poll the oldest job any more: stop it instead of letting it run on.
                    let (_, old) = all.remove(0);
                    old.run.cap.cancel.store(true, Ordering::Relaxed);
                }
                all.push((
                    id,
                    Suspended { run, queue, custom_cmd, timeout_secs, raw: opts.raw, warnings: opts.warnings, focus: opts.focus.clone() },
                ));
                return Ok(report);
            }
        }
    }
    let max = if is_mcp_mode() {
        output_budget()
    } else if opts.raw {
        24_000
    } else {
        output_budget()
    };
    Ok(report.chars().take(max).collect())
}

fn is_js_test_file(f: &str) -> bool {
    [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"].iter().any(|e| f.ends_with(e))
}

/// The JS/TS test command for a project: what `scripts.test` runs (`node --test`, vitest, jest, bun,
/// mocha), else an installed vitest/jest, else `node --test` when test files exist, else `npm test`.
/// `sym` is a test/symbol name to filter by; `filter` the fallback name when no files were found.
fn js_test_command(pkg: &Value, files: &[String], sym: Option<&str>, filter: &str) -> String {
    let script = pkg["scripts"]["test"].as_str().unwrap_or("");
    let has_dep = |name: &str| pkg["devDependencies"].get(name).is_some() || pkg["dependencies"].get(name).is_some();
    #[derive(PartialEq)]
    enum Runner { Node, Vitest, Jest, Bun, Mocha, Npm }
    let runner = if script.contains("node --test") || script.contains("node:test") {
        Runner::Node
    } else if script.contains("vitest") {
        Runner::Vitest
    } else if script.contains("jest") {
        Runner::Jest
    } else if script.contains("bun test") {
        Runner::Bun
    } else if script.contains("mocha") {
        Runner::Mocha
    } else if has_dep("vitest") {
        Runner::Vitest
    } else if has_dep("jest") {
        Runner::Jest
    } else if !files.is_empty() {
        Runner::Node
    } else {
        Runner::Npm
    };
    let safe = |s: &str| s.chars().filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ' ')).collect::<String>();
    let list = files.join(" ");
    let tail = if files.is_empty() { filter.to_string() } else { list.clone() };
    match runner {
        Runner::Node => {
            let mut cmd = String::from("node --test");
            if let Some(name) = sym.map(safe).filter(|n| !n.trim().is_empty()) {
                cmd.push_str(&format!(" --test-name-pattern={}", name.trim().replace(' ', "_")));
            }
            if !files.is_empty() {
                cmd.push(' ');
                cmd.push_str(&list);
            }
            cmd
        }
        Runner::Vitest => format!("npx --no-install vitest run {tail}"),
        Runner::Jest => format!("npx --no-install jest {tail}"),
        Runner::Bun => format!("bun test {tail}"),
        Runner::Mocha => format!("npx --no-install mocha {tail}"),
        Runner::Npm => format!("npm test -- {filter}"),
    }
}

/// Synthesize a targeted test command `(dir_prefix, cmd_line)` for `test_for` (a file or symbol).
fn select_test_command(ws: &Path, target: &str, cwd: Option<&Path>) -> Result<(String, String), String> {
    let (test_files, test_names) = super::xref::find_tests_for(ws, target, cwd);

    // Determine project root (check ws root and top-level subdirs).
    let find_manifest = |name: &str| -> Option<String> {
        if ws.join(name).is_file() {
            return Some(String::new());
        }
        for e in std::fs::read_dir(ws).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                let n = e.file_name().to_string_lossy().to_string();
                if !n.starts_with('.') && !ignored_dir(&n) && e.path().join(name).is_file() {
                    return Some(format!("{n}/"));
                }
            }
        }
        None
    };

    let target_ext = resolve_existing(ws, cwd, target, true, false)
        .ok()
        .and_then(|(p, _)| p.extension().map(|e| e.to_string_lossy().to_lowercase()));
    // A path that did not resolve (or whose covering tests are not found yet) still says what
    // language it is, so a JS/TS target is never run through `cargo test` in a mixed monorepo.
    let typed_ext = Path::new(target)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .filter(|e| matches!(e.as_str(), "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" | "go" | "py"));
    let first_ext = test_files
        .first()
        .and_then(|f| Path::new(f).extension().map(|e| e.to_string_lossy().to_lowercase()))
        .or(target_ext)
        .or(typed_ext);

    let filter = test_names
        .first()
        .cloned()
        .unwrap_or_else(|| {
            let base = target.rsplit(['/', '\\', ':']).next().unwrap_or(target);
            base.split('.').next().unwrap_or(base).to_string()
        });

    // Rust project
    if matches!(first_ext.as_deref(), Some("rs") | None) {
        if let Some(pfx) = find_manifest("Cargo.toml") {
            let safe_filter: String = filter.chars().filter(|c| c.is_alphanumeric() || *c == '_' || *c == ':').collect();
            let cmd = if safe_filter.is_empty() {
                "cargo test".to_string()
            } else {
                format!("cargo test {safe_filter}")
            };
            return Ok((pfx, cmd));
        }
    }
    // JS / TS project
    if matches!(first_ext.as_deref(), Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts") | None) {
        if let Some(pfx) = find_manifest("package.json") {
            let pkg: Value = std::fs::read_to_string(ws.join(&pfx).join("package.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            let rel_files: Vec<String> = test_files
                .iter()
                .filter(|f| is_js_test_file(f))
                .take(4)
                .map(|f| f.strip_prefix(&pfx).unwrap_or(f).to_string())
                .collect();
            let cmd = js_test_command(&pkg, &rel_files, test_names.first().map(String::as_str), &filter);
            return Ok((pfx, cmd));
        }
    }
    // Go project
    if matches!(first_ext.as_deref(), Some("go") | None) {
        if let Some(pfx) = find_manifest("go.mod") {
            let pkg = test_files
                .first()
                .and_then(|f| Path::new(f.strip_prefix(&pfx).unwrap_or(f)).parent())
                .map(|d| format!("./{}", d.to_string_lossy().replace('\\', "/")))
                .unwrap_or_else(|| "./...".into());
            let cmd = if !filter.is_empty() {
                format!("go test {pkg} -run {filter}")
            } else {
                format!("go test {pkg}")
            };
            return Ok((pfx, cmd));
        }
    }
    // Python project
    if matches!(first_ext.as_deref(), Some("py") | None) {
        if let Some(pfx) = find_manifest("pyproject.toml").or_else(|| find_manifest("pytest.ini")) {
            let py_files: Vec<&str> = test_files.iter().filter(|f| f.ends_with(".py")).take(4).map(String::as_str).collect();
            let cmd = if !py_files.is_empty() {
                format!("pytest {}", py_files.join(" "))
            } else {
                format!("pytest -k {filter}")
            };
            return Ok((pfx, cmd));
        }
    }
    Err(format!("could not auto-detect a test runner for `{target}` (pass an explicit `cmd`)"))
}

pub fn check(ws: &Path, cmd: Option<&str>, timeout_secs: u64, opts: CheckOpts) -> Result<String, String> {
    if let Some(act) = opts.action.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        match act.to_ascii_lowercase().as_str() {
            "list" => {
                let all = SUSPENDED.lock().unwrap_or_else(|e| e.into_inner());
                if all.is_empty() {
                    return Ok("No active background check jobs.".into());
                }
                let mut out = format!("Active background check jobs ({}):\n", all.len());
                for (id, s) in all.iter() {
                    let latest = s
                        .run
                        .cap
                        .last_line()
                        .map(|l| format!("; latest: {}", clip(&l, 80)))
                        .unwrap_or_default();
                    if s.run.done.load(Ordering::Acquire) {
                        out.push_str(&format!("  {id}: {} (done, ready to collect: check {{\"job\":\"{id}\"}})\n", s.run.job.2));
                    } else {
                        out.push_str(&format!(
                            "  {id}: {} (running {:.0}s{latest})\n",
                            s.run.job.2,
                            s.run.started.elapsed().as_secs_f64()
                        ));
                    }
                }
                return Ok(out);
            }
            "cancel" => {
                let target = opts.job.as_deref().map(str::trim).unwrap_or("");
                let mut all = SUSPENDED.lock().unwrap_or_else(|e| e.into_inner());
                if target.eq_ignore_ascii_case("all") {
                    let n = all.len();
                    for (_, s) in all.drain(..) {
                        s.run.cap.cancel.store(true, Ordering::Relaxed);
                    }
                    return Ok(format!("Cancelled {n} background check job(s)."));
                }
                if target.is_empty() {
                    return Err("`check` cancel requires `job` (a job id like `chk-1`, or `all`)".into());
                }
                let Some(pos) = all.iter().position(|(k, _)| k == target) else {
                    return Err(format!("unknown check job `{target}`"));
                };
                let (id, s) = all.remove(pos);
                s.run.cap.cancel.store(true, Ordering::Relaxed);
                return Ok(format!("Cancelled check job `{id}` ({}).", s.run.job.2));
            }
            other => return Err(format!("unknown check action `{other}` (list|cancel)")),
        }
    }
    if let Some(id) = opts.job.as_deref().map(str::trim).filter(|j| !j.is_empty()) {
        let taken = {
            let mut all = SUSPENDED.lock().unwrap_or_else(|e| e.into_inner());
            all.iter().position(|(k, _)| k == id).map(|i| all.remove(i).1)
        };
        let Some(s) = taken else {
            return Err(format!("unknown check job `{id}` (already reported, or this server restarted)"));
        };
        // Report options set on the original call carry over; a poll may still turn more on.
        let opts = CheckOpts {
            wait: opts.wait.or(Some(POLL_WAIT_SECS)),
            raw: opts.raw || s.raw,
            warnings: opts.warnings || s.warnings,
            focus: opts.focus.clone().or_else(|| s.focus.clone()),
            ..opts
        };
        // Earlier jobs' results were already part of the first reply; keep only what follows.
        return drive(ws, s.queue, String::new(), s.custom_cmd, s.timeout_secs, &opts, Some(s.run));
    }
    if let Some(target) = opts.test_for.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        let (prefix, auto_cmd) = select_test_command(ws, target, opts.cwd.as_deref())?;
        let note = format!("(auto-selected test command for `{target}`: `{auto_cmd}`)\n");
        let label = short_label(&auto_cmd);
        let jobs = VecDeque::from(vec![(prefix, auto_cmd, label)]);
        return drive(ws, jobs, note, true, timeout_secs, &opts, None);
    }
    let cmd = cmd.map(str::trim).filter(|c| !c.is_empty());
    // Folder: explicit `dir` > caller's cwd (custom command) > inferred from the command's manifest.
    let explicit = match opts.dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => {
            let (full, note) = resolve_existing(ws, opts.cwd.as_deref(), d, false, true)?;
            Some((dir_prefix(ws, &full), note))
        }
        None => None,
    };
    let mut report = String::new();
    let jobs: Vec<Job> = match (cmd, explicit) {
        (Some(c), Some((prefix, note))) => {
            if let Some(n) = note {
                report.push_str(&format!("{n}\n"));
            }
            vec![(prefix, c.to_string(), short_label(c))]
        }
        (Some(c), None) => {
            let from_cwd = opts
                .cwd
                .as_deref()
                .filter(|d| d.is_dir() && rel_of(ws, d) != norm_slashes(d))
                .map(|d| dir_prefix(ws, d))
                .filter(|p| !p.is_empty());
            let prefix = from_cwd.or_else(|| infer_dir(ws, c)).unwrap_or_default();
            vec![(prefix, c.to_string(), short_label(c))]
        }
        (None, Some((prefix, note))) => {
            if let Some(n) = note {
                report.push_str(&format!("{n}\n"));
            }
            let base = if prefix.is_empty() { ws.to_path_buf() } else { ws.join(prefix.trim_end_matches('/')) };
            detect_checks(&base).into_iter().map(|(p, c, l)| (format!("{prefix}{p}"), c, l)).collect()
        }
        (None, None) => detect_checks(ws),
    };
    if jobs.is_empty() {
        return Err("no project detected (Cargo.toml / tsconfig.json / go.mod / *.sln / *.csproj); pass a command, e.g. vx check npm test (and `dir` to pick a folder)".into());
    }
    let multi = jobs.len() > 1 || jobs.iter().any(|(p, ..)| !p.is_empty());
    let jobs: VecDeque<Job> = jobs
        .into_iter()
        .map(|(p, c, l)| {
            let l = if multi && !p.is_empty() { format!("{l} [{}]", p.trim_end_matches('/')) } else { l };
            (p, c, l)
        })
        .collect();
    drive(ws, jobs, report, cmd.is_some(), timeout_secs, &opts, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vireo-chk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn js_runner_comes_from_package_json_not_substring_guesses() {
        let files = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let node = json!({"scripts": {"test": "node --test"}});
        assert_eq!(js_test_command(&node, &files(&["test/a.test.mjs"]), None, "a"), "node --test test/a.test.mjs");
        assert_eq!(
            js_test_command(&node, &files(&["test/a.test.mjs"]), Some("adds numbers"), "a"),
            "node --test --test-name-pattern=adds_numbers test/a.test.mjs"
        );
        // A dependency that merely mentions vitest in its name/description does not pick the runner.
        let deceptive = json!({"description": "works with vitest and jest", "dependencies": {"left-pad": "1"}});
        assert_eq!(js_test_command(&deceptive, &files(&["t/a.test.js"]), None, "a"), "node --test t/a.test.js");
        let vitest = json!({"devDependencies": {"vitest": "^1"}});
        assert_eq!(js_test_command(&vitest, &files(&["src/a.test.ts"]), None, "a"), "npx --no-install vitest run src/a.test.ts");
        let jest = json!({"scripts": {"test": "jest --ci"}});
        assert_eq!(js_test_command(&jest, &[], None, "adds"), "npx --no-install jest adds");
        assert_eq!(js_test_command(&json!({"scripts": {"test": "bun test"}}), &files(&["a.test.ts"]), None, "a"), "bun test a.test.ts");
        assert_eq!(js_test_command(&json!({"scripts": {"test": "mocha"}}), &[], None, "a"), "npx --no-install mocha a");
        assert_eq!(js_test_command(&json!({"name": "x"}), &[], None, "a"), "npm test -- a");
    }

    #[test]
    fn select_test_command_keeps_mjs_cjs_and_never_runs_cargo_for_js_targets() {
        let ws = tmp("node");
        std::fs::write(ws.join("package.json"), "{\"scripts\": {\"test\": \"node --test\"}}").unwrap();
        std::fs::write(ws.join("calc.mjs"), "export const add = (a, b) => a + b;\n").unwrap();
        std::fs::create_dir_all(ws.join("test")).unwrap();
        std::fs::write(ws.join("test/calc.test.mjs"), "import { add } from '../calc.mjs';\n").unwrap();
        std::fs::write(ws.join("test/calc.test.cjs"), "const { add } = require('../calc.cjs');\n").unwrap();
        let (pfx, cmd) = select_test_command(&ws, "calc.mjs", None).unwrap();
        assert_eq!(pfx, "");
        assert!(cmd.starts_with("node --test") && cmd.contains("calc.test.mjs") && cmd.contains("calc.test.cjs"), "{cmd}");

        // Mixed monorepo: a JS target with no covering tests (or a path that does not exist) is
        // still a JS run, never `cargo test`.
        let mono = tmp("mono");
        std::fs::write(mono.join("Cargo.toml"), "[package]\nname = \"x\"\nversion = \"0.1.0\"\n").unwrap();
        std::fs::create_dir_all(mono.join("web/src")).unwrap();
        std::fs::write(mono.join("web/package.json"), "{\"devDependencies\": {\"vitest\": \"1\"}}").unwrap();
        std::fs::write(mono.join("web/src/foo.ts"), "export const foo = 1;\n").unwrap();
        for target in ["web/src/foo.ts", "web/src/missing.ts"] {
            let (pfx, cmd) = select_test_command(&mono, target, None).unwrap();
            assert_eq!(pfx, "web/", "{target}");
            assert!(cmd.starts_with("npx --no-install vitest run"), "{target}: {cmd}");
        }
    }

    #[test]
    fn focus_changed_says_when_every_error_is_in_an_untouched_file() {
        let ws = tmp("focus");
        std::fs::write(ws.join("old.rs"), "fn old() {\n    let x: i32 = \"bad\";\n}\n").unwrap();
        let raw = "error[E0308]: mismatched types\n --> old.rs:2:18\n  |\n2 |     let x: i32 = \"bad\";\n  |                  ^^^^^ expected `i32`, found `&str`\n";
        let diags = parse_diags(raw, "");
        let out = render_diags_focused(&ws, &diags, "cargo check", 0.1, false, true);
        assert!(out.contains("(0 errors in changed files; showing 1 error(s) in untouched files)"), "{out}");
        // Without `focus` there is nothing to explain.
        assert!(!render_diags_focused(&ws, &diags, "cargo check", 0.1, false, false).contains("0 errors in changed files"));
    }

    #[test]
    fn finished_background_jobs_are_listed_as_ready_and_keep_their_options() {
        let ws = tmp("jobs");
        // `wait: 0` parks the job at once; it finishes on its own right after.
        let first = check(&ws, Some("cargo --version"), 60, CheckOpts { wait: Some(0), raw: true, ..Default::default() }).unwrap();
        let id = first.split("job ").nth(1).and_then(|s| s.split(|c: char| !(c.is_alphanumeric() || c == '-')).next()).expect("parked job id").to_string();
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut listing = String::new();
        while Instant::now() < deadline {
            listing = check(&ws, None, 60, CheckOpts { action: Some("list".into()), ..Default::default() }).unwrap();
            if listing.contains(&format!("{id}:")) && listing.contains("done, ready to collect") {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let line = listing.lines().find(|l| l.contains(&format!("{id}:"))).unwrap_or_default();
        assert!(line.contains("done, ready to collect") && !line.contains("running"), "{listing}");
        // Collecting the result still works after being listed, and `raw` from the first call stuck.
        let got = check(&ws, None, 60, CheckOpts { job: Some(id), ..Default::default() }).unwrap();
        assert!(got.contains("exit 0"), "raw output kept: {got}");
    }
}
