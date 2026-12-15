//! Anchored Git intelligence: `status`, anchored `diff` (with live line numbers, `@rN`, and
//! changed-symbol summaries), coalesced `blame`, and compact `log`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use super::doc::Doc;
use super::journal;
use super::symbols::{enclosing_symbol, lang_for, qualified, symbols, Lang};
use super::util::{command, output_budget, rel_of, resolve_existing, resolve_with_cwd, run_capture};
use super::view::{resolve_target, use_explicit_hashes};

#[derive(Clone, Debug, Default)]
pub struct GitOpts {
    pub path: Option<String>,
    pub target: Option<String>,
    pub base: Option<String>,
    pub staged: bool,
    pub stat: bool,
    pub limit: usize,
    /// `stash` sub-operation: list (default) | show | push | pop | apply | drop.
    pub subcommand: Option<String>,
    /// `stash push -m <message>`.
    pub message: Option<String>,
    /// `stash push -u`.
    pub include_untracked: bool,
}

/// True when `action` (and, for `stash`, its sub-operation) cannot change the repository or the
/// working tree. Read-only mode, concurrent execution and `explore` only admit these.
pub fn is_read_only_git(action: &str, sub: Option<&str>) -> bool {
    match action.trim().to_ascii_lowercase().as_str() {
        "stash" => matches!(sub.map(|s| s.trim().to_ascii_lowercase()).as_deref(), None | Some("") | Some("list") | Some("show")),
        _ => true, // status | diff | blame | log | show (unknown actions just error)
    }
}

fn run_git_full(ws: &Path, args: &[&str]) -> Result<super::util::RunOut, String> {
    let mut cmd = command("git");
    cmd.current_dir(ws).args(["-c", "core.quotepath=off"]).args(args);
    run_capture(cmd, Duration::from_secs(30)).map_err(|e| format!("git failed to start: {e}"))
}

/// A ref/revision typed by the caller must never be read by git as an option (`--output=...`).
fn safe_rev(raw: &str) -> Result<&str, String> {
    let r = raw.trim();
    if r.starts_with('-') {
        Err(format!("invalid ref `{r}` (must not start with `-`)"))
    } else {
        Ok(r)
    }
}

fn run_git(ws: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = command("git");
    cmd.current_dir(ws).args(["-c", "core.quotepath=off"]).args(args);
    let out = run_capture(cmd, Duration::from_secs(15)).map_err(|e| format!("git failed to start: {e}"))?;
    if out.code != 0 {
        let msg = out.stderr.trim();
        return Err(if msg.is_empty() {
            format!("git {} failed (exit {})", args.first().copied().unwrap_or(""), out.code)
        } else {
            format!("git error: {}", msg.lines().take(4).collect::<Vec<_>>().join("\n"))
        });
    }
    Ok(out.stdout)
}

pub fn git_op(ws: &Path, action: &str, opts: &GitOpts, cwd: Option<&Path>) -> Result<String, String> {
    git_op_budget(ws, action, opts, cwd, output_budget())
}

/// The workspace-relative `path` of a git call. History commands may name a file that no longer
/// exists on disk (deleted/renamed) as long as git knows it.
fn resolve_rel_path(ws: &Path, cwd: Option<&Path>, act: &str, opts: &GitOpts) -> Result<Option<String>, String> {
    let Some(p) = opts.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) else { return Ok(None) };
    match resolve_existing(ws, cwd, p, true, true) {
        Ok((full, _)) => Ok(Some(rel_of(ws, &full))),
        Err(e) if matches!(act, "diff" | "log" | "show") => match resolve_with_cwd(ws, cwd, p) {
            Ok(full) if !full.exists() => {
                let rel = rel_of(ws, &full);
                let known = run_git(ws, &["log", "--all", "-n1", "--format=%h", "--", &rel]).is_ok_and(|o| !o.trim().is_empty());
                if known { Ok(Some(rel)) } else { Err(e) }
            }
            _ => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Structured git for scripts: `status` -> `{branch, entries: [{status, path}]}`, `log` ->
/// `{commits: [{hash, subject}]}`, `diff` with `stat` -> `{files: [{file, changes}]}`; everything
/// else (full patches, blame, show, stash) -> `{text}`.
#[allow(dead_code)] // `vx run` only
pub(crate) fn git_json(ws: &Path, action: &str, opts: &GitOpts, cwd: Option<&Path>) -> Result<serde_json::Value, String> {
    use serde_json::json;
    let act = action.trim().to_ascii_lowercase();
    let act = if act.is_empty() { "status" } else { act.as_str() };
    let structured = match act {
        "status" | "log" => true,
        "diff" => opts.stat,
        _ => false,
    };
    if !structured {
        return git_op_budget(ws, act, opts, cwd, output_budget()).map(|text| json!({ "text": text }));
    }
    for r in [opts.base.as_deref(), opts.target.as_deref()].into_iter().flatten() {
        if !matches!(r.trim(), "--staged" | "--cached") {
            safe_rev(r)?;
        }
    }
    let rel_path = resolve_rel_path(ws, cwd, act, opts)?;
    let mut args: Vec<String> = match act {
        "status" => vec!["status".into(), "--porcelain=v1".into(), "-b".into(), "-uall".into()],
        "log" => vec![
            "log".into(),
            format!("-n{}", if opts.limit == 0 { 15 } else { opts.limit.clamp(1, 100) }),
            "--format=%h%x09%s".into(),
        ],
        _ => vec!["diff".into(), "--no-color".into(), "--numstat".into()],
    };
    let base = opts.base.as_deref().map(str::trim).filter(|b| !b.is_empty());
    if act == "diff" {
        if opts.staged || matches!(base, Some("staged" | "--staged" | "--cached")) {
            args.push("--cached".into());
        } else if let Some(b) = base {
            args.push(b.to_string());
        }
    } else if act == "log" {
        if let Some(b) = base {
            args.push(b.to_string());
        }
    }
    if let Some(p) = rel_path {
        args.push("--".into());
        args.push(p);
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let raw = run_git(ws, &arg_refs)?;
    Ok(match act {
        "status" => {
            let mut lines = raw.lines();
            let branch = lines
                .next()
                .and_then(|l| l.strip_prefix("## "))
                .map(|b| b.split("...").next().unwrap_or(b).trim().to_string());
            let entries: Vec<_> = lines
                .filter(|l| l.len() >= 4)
                .map(|l| json!({ "status": l[..2].trim(), "path": l[3..].trim_matches('"') }))
                .collect();
            json!({ "branch": branch, "entries": entries })
        }
        "log" => {
            let commits: Vec<_> = raw
                .lines()
                .filter_map(|l| l.split_once('\t'))
                .map(|(hash, subject)| json!({ "hash": hash, "subject": subject }))
                .collect();
            json!({ "commits": commits })
        }
        _ => {
            // `added<TAB>deleted<TAB>path` (`-` for binary files).
            let files: Vec<_> = raw
                .lines()
                .filter_map(|l| {
                    let mut p = l.splitn(3, '\t');
                    let (a, d, f) = (p.next()?, p.next()?, p.next()?);
                    Some(json!({ "file": f, "changes": format!("+{a} -{d}") }))
                })
                .collect();
            json!({ "files": files })
        }
    })
}

pub(crate) fn git_op_budget(
    ws: &Path,
    action: &str,
    opts: &GitOpts,
    cwd: Option<&Path>,
    budget: usize,
) -> Result<String, String> {
    let act = action.trim().to_ascii_lowercase();
    let act = if act.is_empty() { "status" } else { act.as_str() };
    for r in [opts.base.as_deref(), opts.target.as_deref()].into_iter().flatten() {
        if !matches!(r.trim(), "--staged" | "--cached") && act != "blame" {
            safe_rev(r)?;
        }
    }
    let rel_path = resolve_rel_path(ws, cwd, act, opts)?;
    match act {
        "status" => git_status(ws, rel_path.as_deref(), budget),
        "show" => git_show(ws, rel_path.as_deref(), opts, budget),
        "stash" => git_stash(ws, rel_path.as_deref(), opts, budget),
        "diff" => git_diff(ws, rel_path.as_deref(), opts, budget),
        "blame" => {
            let rel = rel_path.ok_or_else(|| "git blame requires `path`".to_string())?;
            git_blame(ws, &rel, opts.target.as_deref(), budget)
        }
        "log" => git_log(ws, rel_path.as_deref(), opts, budget),
        other => Err(format!("unknown git action `{other}` (status|diff|blame|log|show|stash)")),
    }
}

fn git_status(ws: &Path, rel_path: Option<&str>, budget: usize) -> Result<String, String> {
    let mut args = vec!["status", "--porcelain=v1", "-b", "-uall"];
    if let Some(p) = rel_path {
        args.push("--");
        args.push(p);
    }
    let raw = run_git(ws, &args)?;
    let mut lines = raw.lines();
    let branch = lines
        .next()
        .and_then(|l| l.strip_prefix("## "))
        .unwrap_or("(detached)");
    let mut staged: Vec<String> = Vec::new();
    let mut modified: Vec<String> = Vec::new();
    let mut untracked: Vec<String> = Vec::new();
    for l in lines {
        if l.len() < 4 {
            continue;
        }
        let b = l.as_bytes();
        let (x, y) = (b[0] as char, b[1] as char);
        let p = l[3..].trim_matches('"').to_string();
        if x == '?' && y == '?' {
            untracked.push(p);
        } else {
            if x != ' ' && x != '?' {
                staged.push(format!("{x} {p}"));
            }
            if y != ' ' && y != '?' {
                modified.push(format!("{y} {p}"));
            }
        }
    }
    let mut out = format!("# git status ({branch})\n");
    if staged.is_empty() && modified.is_empty() && untracked.is_empty() {
        out.push_str("Clean working tree.\n");
        return Ok(out);
    }
    let push_section = |out: &mut String, title: &str, items: &[String]| {
        if items.is_empty() {
            return;
        }
        out.push_str(&format!("{title} ({}):\n", items.len()));
        for (i, item) in items.iter().enumerate() {
            if out.len() + item.len() + 64 > budget {
                out.push_str(&format!("  …[+{} more]\n", items.len() - i));
                break;
            }
            out.push_str(&format!("  {item}\n"));
        }
    };
    push_section(&mut out, "Staged", &staged);
    push_section(&mut out, "Modified", &modified);
    push_section(&mut out, "Untracked", &untracked);
    Ok(out)
}

struct DiffFile {
    rel: String,
    status: char, // 'M', 'A', 'D', 'R'
    hunks: Vec<(usize, Vec<(char, Option<usize>, String)>)>, // (new_start, [(tag, live_line, text)])
    changed_rows0: Vec<usize>,
    binary: bool,
    mode_change: bool,
}

fn parse_unified_diff(raw: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let hunk_re = lazy_re!(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@");
    let mut cur: Option<DiffFile> = None;
    let mut cur_new_line = 0usize;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(f) = cur.take() {
                files.push(f);
            }
            // Extract `b/<path>` from `diff --git a/... b/...`
            let rel = rest
                .split_once(" b/")
                .map(|(_, b)| b.trim_matches('"').to_string())
                .unwrap_or_default();
            cur = Some(DiffFile {
                rel,
                status: 'M',
                hunks: Vec::new(),
                changed_rows0: Vec::new(),
                binary: false,
                mode_change: false,
            });
            continue;
        }
        let Some(f) = cur.as_mut() else { continue };
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            f.binary = true;
        } else if line.starts_with("old mode ") || line.starts_with("new mode ") {
            f.mode_change = true;
        } else if line.starts_with("new file mode") {
            f.status = 'A';
        } else if line.starts_with("deleted file mode") {
            f.status = 'D';
        } else if line.starts_with("rename to ") {
            f.status = 'R';
            f.rel = line["rename to ".len()..].trim_matches('"').to_string();
        } else if let Some(b_path) = line.strip_prefix("+++ b/") {
            f.rel = b_path.trim_matches('"').to_string();
        } else if let Some(c) = hunk_re.captures(line) {
            cur_new_line = c[1].parse().unwrap_or(1);
            f.hunks.push((cur_new_line, Vec::new()));
        } else if let Some((_, hlines)) = f.hunks.last_mut() {
            if let Some(added) = line.strip_prefix('+') {
                let ln = cur_new_line;
                cur_new_line += 1;
                if ln >= 1 {
                    f.changed_rows0.push(ln - 1);
                }
                hlines.push(('+', Some(ln), added.to_string()));
            } else if let Some(removed) = line.strip_prefix('-') {
                if cur_new_line >= 1 {
                    f.changed_rows0.push(cur_new_line.saturating_sub(1));
                }
                hlines.push(('-', None, removed.to_string()));
            } else if let Some(ctx) = line.strip_prefix(' ') {
                let ln = cur_new_line;
                cur_new_line += 1;
                hlines.push((' ', Some(ln), ctx.to_string()));
            }
        }
    }
    if let Some(f) = cur {
        files.push(f);
    }
    files
}

fn changed_symbols_summary(rel: &str, doc: &Doc, changed_rows0: &[usize]) -> String {
    if changed_rows0.is_empty() {
        return String::new();
    }
    let Some(lang) = lang_for(rel).filter(|l| *l != Lang::Json) else { return String::new() };
    let syms = symbols(lang, &doc.to_text());
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for &r in changed_rows0 {
        if let Some(s) = enclosing_symbol(&syms, r) {
            let q = qualified(s);
            if seen.insert(q.clone()) {
                names.push(q);
            }
        }
    }
    if names.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = names.iter().take(6).map(String::as_str).collect();
    let more = if names.len() > 6 { format!(" +{}", names.len() - 6) } else { String::new() };
    format!(" (in {}{more})", shown.join(", "))
}

/// Render parsed diff files under `budget`. `anchored`: the new-side line numbers are the live
/// working-tree lines, so they carry hashes / `@rN` and changed symbols. A historical diff
/// (`a..b`, `show`, `stash show`) prints `N:` instead, which is never a valid edit anchor.
fn render_diff_files(ws: &Path, files: &[DiffFile], budget: usize, anchored: bool) -> String {
    let explicit_hashes = use_explicit_hashes(false);
    let mut out = String::new();
    for (idx, f) in files.iter().enumerate() {
        if out.len() + 200 > budget {
            let rest: Vec<&str> = files[idx..].iter().map(|x| x.rel.as_str()).collect();
            out.push_str(&format!(
                "…[{} more file(s) omitted: {}; narrow with `path`]\n",
                rest.len(),
                rest.join(", ")
            ));
            break;
        }
        let full = ws.join(&f.rel);
        let doc_opt = if anchored { std::fs::read_to_string(&full).ok().map(|t| Doc::parse(&t)) } else { None };
        let sym_note = doc_opt
            .as_ref()
            .map(|d| changed_symbols_summary(&f.rel, d, &f.changed_rows0))
            .unwrap_or_default();
        let label = if f.binary {
            " (binary)"
        } else if f.hunks.is_empty() && f.mode_change {
            " (mode change)"
        } else {
            ""
        };

        let mut shown_rows: Vec<usize> = Vec::new();
        let mut body = String::new();
        let mut capped = false;
        for (hi, (_, hlines)) in f.hunks.iter().enumerate() {
            if hi > 0 {
                body.push_str("--\n");
            }
            for (tag, live_ln, text) in hlines {
                if out.len() + body.len() + 180 > budget {
                    body.push_str("…[hunk truncated to fit budget]\n");
                    capped = true;
                    break;
                }
                let clipped: String = text.chars().take(180).collect();
                match live_ln {
                    Some(ln) => {
                        let mark = if *tag == '+' { "+" } else { " " };
                        if !anchored {
                            body.push_str(&format!("{ln}:{mark}{clipped}\n"));
                            continue;
                        }
                        if *ln >= 1 {
                            shown_rows.push(ln - 1);
                        }
                        let prefix = if explicit_hashes {
                            let h = doc_opt
                                .as_ref()
                                .and_then(|d| d.lines.get(ln - 1))
                                .map(|l| super::doc::line_hash(l))
                                .unwrap_or_else(|| super::doc::line_hash(text));
                            format!("{ln}#{h}")
                        } else {
                            ln.to_string()
                        };
                        body.push_str(&format!("{prefix}|{mark}{clipped}\n"));
                    }
                    None => {
                        body.push_str(&format!("   -{clipped}\n"));
                    }
                }
            }
            if capped {
                break;
            }
        }
        let rev_tag = doc_opt
            .as_ref()
            .and_then(|d| journal::note_shown(&full, d, &shown_rows))
            .map(|r| format!(" @r{r}"))
            .unwrap_or_default();
        out.push_str(&format!("{} {}{label}{rev_tag}{sym_note}\n{body}", f.status, f.rel));
    }
    out
}

/// Cut stat-style output (one line per file) to `budget`, saying how many lines were left out.
fn clip_stat(raw: &str, budget: usize) -> String {
    let (mut out, info) = super::util::clip_lines(raw, budget.saturating_sub(64));
    if let Some((shown, total)) = info {
        out.push_str(&format!("…[+{} more lines; narrow with `path`]\n", total - shown));
    }
    out
}

fn git_diff(ws: &Path, rel_path: Option<&str>, opts: &GitOpts, budget: usize) -> Result<String, String> {
    let mut args: Vec<String> = vec!["diff".into(), "--no-color".into()];
    if opts.stat {
        args.push("--stat".into());
    } else {
        args.push("-U3".into());
    }
    let base = opts.base.as_deref().map(str::trim).filter(|b| !b.is_empty());
    // `a..b` / `a...b` compares two commits: its lines are historical, never the working tree.
    let historical = base.is_some_and(|b| b.contains(".."));
    if opts.staged || matches!(base, Some("staged" | "--staged" | "--cached")) {
        args.push("--cached".into());
    } else if let Some(b) = base {
        args.push(b.to_string());
    }
    if let Some(p) = rel_path {
        args.push("--".into());
        args.push(p.to_string());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let raw = run_git(ws, &arg_refs)?;
    if raw.trim().is_empty() {
        return Ok("No diff (working tree matches target).".into());
    }
    if opts.stat {
        return Ok(clip_stat(&raw, budget));
    }
    let files = parse_unified_diff(&raw);
    if files.is_empty() {
        return Ok(raw.chars().take(budget).collect());
    }
    let mut out = String::new();
    if historical {
        out.push_str("(commit range: line numbers are historical, not working-tree anchors; `view` the file to edit)\n");
    }
    out.push_str(&render_diff_files(ws, &files, budget.saturating_sub(out.len()), !historical));
    Ok(out)
}

/// `git show`: commit header plus its diffstat (`stat: true`) or patch, optionally limited to `path`.
fn git_show(ws: &Path, rel_path: Option<&str>, opts: &GitOpts, budget: usize) -> Result<String, String> {
    let rev = [opts.base.as_deref(), opts.target.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|r| !r.is_empty())
        .unwrap_or("HEAD");
    let rev = safe_rev(rev)?;
    let head = run_git(ws, &["show", "-s", "--no-color", "--format=commit %h  %cs  %an%n%s%n%n%b", rev])?;
    let mut out = String::new();
    for line in head.trim_end().lines() {
        out.push_str(&line.chars().take(200).collect::<String>());
        out.push('\n');
    }
    let mut args: Vec<&str> = vec!["show", "--no-color", "--format=", rev];
    if opts.stat {
        args.insert(2, "--stat");
    } else {
        args.insert(2, "-U3");
    }
    if let Some(p) = rel_path {
        args.push("--");
        args.push(p);
    }
    let raw = run_git(ws, &args)?;
    if raw.trim().is_empty() {
        out.push_str("(no file changes)\n");
        return Ok(out);
    }
    if opts.stat {
        out.push_str(&clip_stat(&raw, budget.saturating_sub(out.len())));
        return Ok(out);
    }
    let files = parse_unified_diff(&raw);
    out.push_str(&render_diff_files(ws, &files, budget.saturating_sub(out.len()), false));
    Ok(out)
}

/// Normalize a stash ref: `0` / `2` -> `stash@{N}`; `stash@{N}` as is; anything else is refused.
fn stash_ref(target: Option<&str>) -> Result<String, String> {
    match target.map(str::trim).filter(|t| !t.is_empty()) {
        None => Ok("stash@{0}".into()),
        Some(t) if t.bytes().all(|b| b.is_ascii_digit()) => Ok(format!("stash@{{{t}}}")),
        Some(t) if t.starts_with("stash@{") && t.ends_with('}') => Ok(t.to_string()),
        Some(t) => Err(format!("invalid stash ref `{t}` (use `stash@{{N}}` or just N)")),
    }
}

fn compact_files(names: &[String]) -> String {
    let shown: Vec<&str> = names.iter().take(8).map(String::as_str).collect();
    let more = if names.len() > 8 { format!(" +{} more", names.len() - 8) } else { String::new() };
    format!("{} file(s): {}{more}", names.len(), shown.join(", "))
}

/// `git stash`: `list` (default) and `show` are read-only; `push` / `pop` / `apply` / `drop` change
/// the working tree or the stash list and are refused wherever read-only access is required.
fn git_stash(ws: &Path, rel_path: Option<&str>, opts: &GitOpts, budget: usize) -> Result<String, String> {
    let sub = opts.subcommand.as_deref().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).unwrap_or_else(|| "list".into());
    match sub.as_str() {
        "list" => {
            let limit = if opts.limit == 0 { 15 } else { opts.limit.clamp(1, 100) };
            let raw = run_git(ws, &["stash", "list", "--format=%gd  %cs  %gs"])?;
            if raw.trim().is_empty() {
                return Ok("No stashes.\n".into());
            }
            let total = raw.lines().count();
            let mut out: String = raw.lines().take(limit).map(|l| format!("{l}\n")).collect();
            if total > limit {
                out.push_str(&format!("…[+{} more stashes; raise `limit`]\n", total - limit));
            }
            Ok(clip_stat(&out, budget))
        }
        "show" => {
            let r = stash_ref(opts.target.as_deref().or(opts.base.as_deref()))?;
            let mut out = format!("# {r}\n");
            if opts.stat {
                let raw = run_git(ws, &["stash", "show", "--stat", "--no-color", &r])?;
                out.push_str(&clip_stat(&raw, budget.saturating_sub(out.len())));
            } else {
                let raw = run_git(ws, &["stash", "show", "-p", "-U3", "--no-color", &r])?;
                let files = parse_unified_diff(&raw);
                out.push_str(&render_diff_files(ws, &files, budget.saturating_sub(out.len()), false));
            }
            Ok(out)
        }
        "push" | "save" => {
            let before = run_git(ws, &["status", "--porcelain=v1", if opts.include_untracked { "-uall" } else { "-uno" }])?;
            let names: Vec<String> = before.lines().filter(|l| l.len() > 3).map(|l| l[3..].trim_matches('"').to_string()).collect();
            let mut args: Vec<&str> = vec!["stash", "push"];
            if opts.include_untracked {
                args.push("-u");
            }
            if let Some(m) = opts.message.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
                args.push("-m");
                args.push(m);
            }
            if let Some(p) = rel_path {
                args.push("--");
                args.push(p);
            }
            let out = run_git_full(ws, &args)?;
            if out.code != 0 {
                return Err(format!("git stash push failed: {}", out.stderr.trim().lines().take(4).collect::<Vec<_>>().join("\n")));
            }
            let first = out.stdout.lines().next().unwrap_or("").trim();
            if first.starts_with("No local changes") {
                return Ok(format!("{first}\n"));
            }
            Ok(format!("{first}\nstashed {}\n", compact_files(&names)))
        }
        "pop" | "apply" => {
            let r = stash_ref(opts.target.as_deref())?;
            let names: Vec<String> = run_git(ws, &["stash", "show", "--name-only", &r])
                .map(|o| o.lines().map(str::to_string).collect())
                .unwrap_or_default();
            let out = run_git_full(ws, &["stash", &sub, &r])?;
            let all = format!("{}{}", out.stdout, out.stderr);
            if out.code != 0 || all.contains("CONFLICT") {
                let detail: String = all.lines().filter(|l| !l.trim().is_empty()).take(12).collect::<Vec<_>>().join("\n");
                return Err(format!(
                    "git stash {sub} {r} hit conflicts or errors (stash kept if it did not apply cleanly):\n{detail}\nResolve the files above, then `git stash drop {r}` if it is still listed."
                ));
            }
            let dropped = all.lines().find(|l| l.starts_with("Dropped")).map(|l| format!("\n{}", l.trim())).unwrap_or_default();
            Ok(format!("{sub} {r}: restored {}{dropped}\n", compact_files(&names)))
        }
        "drop" => {
            let r = stash_ref(opts.target.as_deref())?;
            let out = run_git_full(ws, &["stash", "drop", &r])?;
            if out.code != 0 {
                return Err(format!("git stash drop failed: {}", out.stderr.trim().lines().take(3).collect::<Vec<_>>().join("\n")));
            }
            Ok(format!("{}\n", out.stdout.trim()))
        }
        other => Err(format!("unknown stash subcommand `{other}` (list|show|push|pop|apply|drop)")),
    }
}

fn format_unix_date(secs: i64) -> String {
    // Civil date from Unix days (Howard Hinnant's algorithm — zero extra dependencies).
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn git_blame(ws: &Path, rel: &str, target: Option<&str>, budget: usize) -> Result<String, String> {
    let full = ws.join(rel);
    let text = std::fs::read_to_string(&full).map_err(|e| format!("cannot read {rel}: {e}"))?;
    let doc = Doc::parse(&text);
    if doc.lines.is_empty() {
        return Ok(format!("# {rel} (empty)\n"));
    }
    let defaulted = target.map(str::trim).filter(|t| !t.is_empty()).is_none();
    let (a0, b0, label) = match target.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => resolve_target(rel, &doc, t)?,
        None => {
            let end = (doc.lines.len() - 1).min(199);
            (0, end, format!("lines 1..{} of {}", end + 1, doc.lines.len()))
        }
    };
    let range_arg = format!("{},{}", a0 + 1, b0 + 1);
    let raw = run_git(ws, &["blame", "--porcelain", "-L", &range_arg, "--", rel])?;

    struct CommitInfo {
        author: String,
        date: String,
        summary: String,
    }
    let mut commits: HashMap<String, CommitInfo> = HashMap::new();
    // (1-based line, commit_sha, line_text)
    let mut rows: Vec<(usize, String, String)> = Vec::new();
    let mut cur_sha = String::new();
    let mut cur_ln = 0usize;
    let mut cur_author = String::new();
    let mut cur_time: i64 = 0;
    let mut cur_summary = String::new();

    for line in raw.lines() {
        if let Some(code) = line.strip_prefix('\t') {
            if !cur_sha.is_empty() && !commits.contains_key(&cur_sha) {
                commits.insert(
                    cur_sha.clone(),
                    CommitInfo {
                        author: cur_author.clone(),
                        date: format_unix_date(cur_time),
                        summary: cur_summary.clone(),
                    },
                );
            }
            rows.push((cur_ln, cur_sha.clone(), code.to_string()));
        } else if let Some(a) = line.strip_prefix("author ") {
            cur_author = a.trim().to_string();
        } else if let Some(t) = line.strip_prefix("author-time ") {
            cur_time = t.trim().parse().unwrap_or(0);
        } else if let Some(s) = line.strip_prefix("summary ") {
            cur_summary = s.trim().chars().take(72).collect();
        } else {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 && parts[0].len() == 40 && parts[0].bytes().all(|b| b.is_ascii_hexdigit()) {
                cur_sha = parts[0].to_string();
                cur_ln = parts[2].parse().unwrap_or(0);
            }
        }
    }

    // Coalesce consecutive lines belonging to the same commit into compact spans.
    let mut spans: Vec<(usize, usize, String, Vec<(usize, String)>)> = Vec::new();
    for (ln, sha, code) in rows {
        if let Some(last) = spans.last_mut() {
            if last.2 == sha && ln == last.1 + 1 {
                last.1 = ln;
                last.3.push((ln, code));
                continue;
            }
        }
        spans.push((ln, ln, sha, vec![(ln, code)]));
    }

    let explicit_hashes = use_explicit_hashes(false);
    let mut shown_rows: Vec<usize> = Vec::new();
    let mut body = String::new();
    let mut last_shown = 0usize;
    let mut capped = false;
    'spans: for (s_ln, e_ln, sha, lines) in &spans {
        let short = if sha.starts_with("0000000") { "uncommitted" } else { &sha[..7.min(sha.len())] };
        let meta = commits.get(sha).map_or_else(
            || String::new(),
            |c| format!(" ({}, {}, \"{}\")", c.date, c.author, c.summary),
        );
        let span_hdr = if s_ln == e_ln {
            format!("[{s_ln}] {short}{meta}\n")
        } else {
            format!("[{s_ln}..{e_ln}] {short}{meta}\n")
        };
        if body.len() + span_hdr.len() + 120 > budget {
            capped = true;
            break;
        }
        body.push_str(&span_hdr);
        for (ln, code) in lines {
            if body.len() + 140 > budget {
                capped = true;
                break 'spans;
            }
            last_shown = *ln;
            if *ln >= 1 {
                shown_rows.push(ln - 1);
            }
            let clipped: String = code.chars().take(160).collect();
            if explicit_hashes {
                body.push_str(&format!("  {ln}#{}|{clipped}\n", super::doc::line_hash(code)));
            } else {
                body.push_str(&format!("  {ln}|{clipped}\n"));
            }
        }
    }
    let n_lines = doc.lines.len();
    if capped {
        let from = if last_shown == 0 { a0 + 1 } else { last_shown + 1 };
        body.push_str(&format!("…[budget reached at line {last_shown}; continue with target \"{from}..{}\"]\n", b0 + 1));
    } else if defaulted && n_lines > b0 + 1 {
        body.push_str(&format!("…[showing lines 1..{} of {n_lines}; continue with target \"{}..{n_lines}\"]\n", b0 + 1, b0 + 2));
    }
    let rev_tag = journal::note_shown(&full, &doc, &shown_rows)
        .map(|r| format!(" @r{r}"))
        .unwrap_or_default();
    Ok(format!("# {rel}{rev_tag} blame ({label})\n{body}"))
}

fn git_log(ws: &Path, rel_path: Option<&str>, opts: &GitOpts, budget: usize) -> Result<String, String> {
    let limit = if opts.limit == 0 { 15 } else { opts.limit.clamp(1, 100) };
    let n_arg = format!("-n{limit}");
    let mut args: Vec<&str> = vec!["log", &n_arg, "--format=%h %cs %an: %s"];
    if opts.stat {
        args.push("--stat");
    }
    let base_owned;
    if let Some(b) = opts.base.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
        base_owned = b.to_string();
        args.push(&base_owned);
    }
    if let Some(p) = rel_path {
        args.push("--");
        args.push(p);
    }
    let raw = run_git(ws, &args)?;
    if raw.trim().is_empty() {
        return Ok("No commits found.".into());
    }
    let mut out = String::new();
    for line in raw.lines() {
        if out.len() + line.len() + 64 > budget {
            out.push_str("…[truncated to fit budget; lower `limit`]\n");
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    Ok(out)
}
