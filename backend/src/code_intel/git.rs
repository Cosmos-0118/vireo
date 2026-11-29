//! Anchored Git intelligence: `status`, anchored `diff` (with live line numbers, `@rN`, and
//! changed-symbol summaries), coalesced `blame`, and compact `log`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use super::doc::Doc;
use super::journal;
use super::symbols::{enclosing_symbol, lang_for, qualified, symbols, Lang};
use super::util::{command, output_budget, rel_of, resolve_existing, run_capture};
use super::view::{resolve_target, use_explicit_hashes};

#[derive(Clone, Debug, Default)]
pub struct GitOpts {
    pub path: Option<String>,
    pub target: Option<String>,
    pub base: Option<String>,
    pub staged: bool,
    pub stat: bool,
    pub limit: usize,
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

pub(crate) fn git_op_budget(
    ws: &Path,
    action: &str,
    opts: &GitOpts,
    cwd: Option<&Path>,
    budget: usize,
) -> Result<String, String> {
    let act = action.trim().to_ascii_lowercase();
    let act = if act.is_empty() { "status" } else { act.as_str() };
    let rel_path = match opts.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => {
            let (full, _) = resolve_existing(ws, cwd, p, true, true)?;
            Some(rel_of(ws, &full))
        }
        None => None,
    };
    match act {
        "status" => git_status(ws, rel_path.as_deref(), budget),
        "diff" => git_diff(ws, rel_path.as_deref(), opts, budget),
        "blame" => {
            let rel = rel_path.ok_or_else(|| "git blame requires `path`".to_string())?;
            git_blame(ws, &rel, opts.target.as_deref(), budget)
        }
        "log" => git_log(ws, rel_path.as_deref(), opts, budget),
        other => Err(format!("unknown git action `{other}` (status|diff|blame|log)")),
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
            });
            continue;
        }
        let Some(f) = cur.as_mut() else { continue };
        if line.starts_with("new file mode") {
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

fn git_diff(ws: &Path, rel_path: Option<&str>, opts: &GitOpts, budget: usize) -> Result<String, String> {
    let mut args: Vec<String> = vec!["diff".into(), "-U3".into(), "--no-color".into()];
    let base = opts.base.as_deref().map(str::trim).filter(|b| !b.is_empty());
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
    let files = parse_unified_diff(&raw);
    if files.is_empty() {
        return Ok(raw.chars().take(budget).collect());
    }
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
        let doc_opt = std::fs::read_to_string(&full).ok().map(|t| Doc::parse(&t));
        let sym_note = doc_opt
            .as_ref()
            .map(|d| changed_symbols_summary(&f.rel, d, &f.changed_rows0))
            .unwrap_or_default();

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
                        let mark = if *tag == '+' { "+" } else { " " };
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
        out.push_str(&format!("{} {}{rev_tag}{sym_note}\n{body}", f.status, f.rel));
    }
    Ok(out)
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
    for (s_ln, e_ln, sha, lines) in &spans {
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
            body.push_str("…[budget reached; narrow `target` range]\n");
            break;
        }
        body.push_str(&span_hdr);
        for (ln, code) in lines {
            if body.len() + 140 > budget {
                body.push_str("…[budget reached; narrow `target` range]\n");
                break;
            }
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
