//! Single-file anchor edits, file creation, and ast-grep structural search/rewrite.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::patch::{apply_ops, apply_patch_opts, closest_hint, seek_lines, sibling_eol};
use super::patch_parse::{parse_edge, AnchorKind, FileOp, Hunk};
use super::doc::{line_hash, parse_anchor_raw_in_doc, read_doc_smart, splice, syntax_note, text_to_lines, Doc};
use super::symbols::{find_symbol, lang_for, symbols, syntax_errors, Lang};
use super::util::{command, invalidate_entries_cache, rel_of, resolve_existing, resolve_new_file, run_capture, with_note};

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_edit(
    ws: &Path,
    full: &Path,
    rel: &str,
    doc: &Doc,
    lang: Option<Lang>,
    before: Option<Vec<(usize, String)>>,
    new_range: Option<(usize, usize)>,
    summary: String,
) -> Result<String, String> {
    let text = doc.to_text();
    let old_bytes = std::fs::read(full).ok();
    let old_text = old_bytes.as_ref().and_then(|b| std::str::from_utf8(b).ok()).map(str::to_string);
    std::fs::write(full, text.as_bytes()).map_err(|e| format!("cannot write {rel}: {e}"))?;
    if let Some(old) = old_text {
        // Remember how rows moved, so anchors printed before this edit still resolve exactly.
        super::journal::record(full, &old, &text, None);
    }
    super::journal::record_undo(
        ws,
        format!("edit {rel}"),
        vec![super::journal::UndoEntry {
            full: full.to_path_buf(),
            rel: rel.to_string(),
            before: old_bytes,
            after: Some(text.as_bytes().to_vec()),
        }],
    );
    let mut msg = summary;
    if let Some((a, b)) = new_range {
        msg.push_str(&if a == b {
            format!(" New anchor: {}.", doc.anchor(a))
        } else {
            format!(" New anchors: {}..{}.", doc.anchor(a), doc.anchor(b))
        });
        // Fresh anchors for the edited block and its neighbours, so a follow-up edit needs no re-view.
        let last = doc.lines.len().saturating_sub(1);
        let (from, to) = (a.saturating_sub(2), (b + 2).min(last));
        if !doc.lines.is_empty() && from <= to {
            let (inner_a, inner_b) = (a.max(from), b.min(to));
            if inner_b.saturating_sub(inner_a) < 12 {
                msg.push_str(&format!("\n{}", doc.hashlines(from, to).trim_end()));
            } else {
                msg.push_str(&format!(
                    "\n{}\n…[{} lines]…\n{}",
                    doc.hashlines(from, inner_a + 5).trim_end(),
                    inner_b - inner_a - 11,
                    doc.hashlines(inner_b - 5, to).trim_end()
                ));
            }
        }
    }
    if let (Some(before), Some(after)) = (before, syntax_errors(lang, &text)) {
        if after.len() > before.len() {
            let pick = new_range
                .and_then(|(a, b)| after.iter().find(|(r, _)| *r + 1 >= a && *r <= b + 1))
                .or_else(|| after.first());
            if let Some((row, m)) = pick {
                let row = (*row).min(doc.lines.len().saturating_sub(1));
                msg.push_str(&format!("\n{}", syntax_note(doc, row, m, "new syntax error")));
            }
        }
    }
    Ok(msg)
}

/// `12#ab..15#cd` (optionally bracketed, as printed by `outline`) given as `start` alone.
fn split_range(start: &str, end: Option<&str>) -> (String, Option<String>) {
    let start = start.trim().trim_start_matches('[').trim_end_matches(']').trim();
    let end = end.map(str::trim).filter(|e| !e.is_empty());
    match (end, start.split_once("..")) {
        (None, Some((a, b))) if !a.trim().is_empty() && !b.trim().is_empty() => {
            (a.trim().to_string(), Some(b.trim().to_string()))
        }
        _ => (start.to_string(), end.map(str::to_string)),
    }
}

pub fn hashline_edit(
    ws: &Path,
    path: &str,
    op: &str,
    start: &str,
    end: Option<&str>,
    new_text: &str,
    cwd: Option<&Path>,
) -> Result<String, String> {
    let (full, rel, doc, note) = read_doc_smart(ws, path, cwd)?;
    hashline_edit_doc(ws, full, rel, doc, op, start, end, new_text).map(|out| with_note(note, out))
}

#[allow(clippy::too_many_arguments)]
fn hashline_edit_doc(
    ws: &Path,
    full: PathBuf,
    rel: String,
    mut doc: Doc,
    op: &str,
    start: &str,
    end: Option<&str>,
    new_text: &str,
) -> Result<String, String> {
    let (start, end) = split_range(start, end);
    let (start, end) = (start.as_str(), end.as_deref());
    let lang = lang_for(&rel);
    let before = syntax_errors(lang, &doc.to_text());
    let s = parse_anchor_raw_in_doc(&doc, &rel, start)?;
    let e = match end {
        Some(e) if !e.trim().is_empty() => parse_anchor_raw_in_doc(&doc, &rel, e)?,
        _ => s.clone(),
    };
    let (r0, r1) = super::journal::locate_any(&full, &doc, &rel, &s, &e)?;
    let new_lines = text_to_lines(new_text);
    match op {
        "replace" | "" => {
            if new_lines.is_empty() {
                return Err(
                    "`new_text` is empty, so a replace would delete the lines. Pass the replacement text, or use op `delete` to remove them."
                        .into(),
                );
            }
            if new_lines.len() == (r1 - r0 + 1)
                && new_lines.iter().zip(&doc.lines[r0..=r1]).all(|(a, b)| a == b)
            {
                return Ok(format!(
                    "No change: new text is identical to {rel} lines {}..{}.",
                    r0 + 1,
                    r1 + 1
                ));
            }
            let (k, removed) = (new_lines.len(), r1 - r0 + 1);
            splice(&mut doc, r0, removed, new_lines);
            let summary = if k == 0 {
                format!("Deleted {rel} lines {}..{} (-{removed}).", r0 + 1, r1 + 1)
            } else {
                format!("Edited {rel} lines {}..{} (+{k} -{removed}).", r0 + 1, r1 + 1)
            };
            let nr = if k > 0 { Some((r0, r0 + k - 1)) } else { None };
            finish_edit(ws, &full, &rel, &doc, lang, before, nr, summary)
        }
        "delete" => {
            splice(&mut doc, r0, r1 - r0 + 1, Vec::new());
            finish_edit(
                ws,
                &full,
                &rel,
                &doc,
                lang,
                before,
                None,
                format!("Deleted {rel} lines {}..{} (-{}).", r0 + 1, r1 + 1, r1 - r0 + 1),
            )
        }
        "insert_after" | "insert_before" => {
            if new_lines.is_empty() {
                return Err("new_text is empty".into());
            }
            let at = if op == "insert_after" { r1 + 1 } else { r0 };
            let k = new_lines.len();
            splice(&mut doc, at, 0, new_lines);
            finish_edit(
                ws,
                &full,
                &rel,
                &doc,
                lang,
                before,
                Some((at, at + k - 1)),
                format!("Inserted {k} line(s) in {rel} at line {}.", at + 1),
            )
        }
        other => Err(format!("unknown edit op `{other}` (replace|insert_after|insert_before|delete)")),
    }
}

pub fn create(ws: &Path, path: &str, content: &str, force: bool, cwd: Option<&Path>) -> Result<String, String> {
    let (full, note) = resolve_new_file(ws, cwd, path)?;
    let rel = rel_of(ws, &full);
    if full.exists() && !force {
        return Err(format!("{rel} already exists (use edit, or force to overwrite)"));
    }
    let before_bytes = std::fs::read(&full).ok();
    if let Some(parent) = full.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    // Match the neighbours' line endings (LF input into a CRLF tree), unless the caller sent CRLF.
    let crlf = content.contains('\n') && !content.contains("\r\n") && sibling_eol(&full) == "\r\n";
    let converted;
    let content = if crlf {
        converted = content.replace('\n', "\r\n");
        converted.as_str()
    } else {
        content
    };
    std::fs::write(&full, content.as_bytes()).map_err(|e| format!("cannot write {rel}: {e}"))?;
    invalidate_entries_cache();
    super::journal::record_undo(
        ws,
        format!("create {rel}"),
        vec![super::journal::UndoEntry {
            full: full.clone(),
            rel: rel.clone(),
            before: before_bytes,
            after: Some(content.as_bytes().to_vec()),
        }],
    );
    let mut msg = format!("Created {rel} ({} bytes{}).", content.len(), if crlf { ", CRLF like its neighbours" } else { "" });
    if let Some(errs) = syntax_errors(lang_for(&rel), content) {
        if let Some((row, m)) = errs.first() {
            msg.push_str(&format!("\n{}", syntax_note(&Doc::parse(content), *row, m, "syntax error")));
        }
    }
    Ok(with_note(note, msg))
}

// --------------------------------- ast-grep ---------------------------------------------------

#[allow(dead_code)]
pub fn ast(
    ws: &Path,
    pattern: &str,
    lang: Option<&str>,
    path: Option<&str>,
    rewrite: Option<&str>,
    dry_run: bool,
    cwd: Option<&Path>,
) -> Result<String, String> {
    ast_with_filters(ws, pattern, lang, path, rewrite, dry_run, cwd, &super::astgrep::AstFilters::default())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ast_with_filters(
    ws: &Path,
    pattern: &str,
    lang: Option<&str>,
    path: Option<&str>,
    rewrite: Option<&str>,
    dry_run: bool,
    cwd: Option<&Path>,
    filters: &super::astgrep::AstFilters<'_>,
) -> Result<String, String> {
    let (target, note) = match path.filter(|p| !p.trim().is_empty()) {
        Some(p) => resolve_existing(ws, cwd, p, true, true)?,
        None => (ws.to_path_buf(), None),
    };
    ast_at(ws, pattern, lang, target, rewrite, dry_run, cwd, filters).map(|out| with_note(note, out))
}

#[allow(clippy::too_many_arguments)]
fn ast_at(
    ws: &Path,
    pattern: &str,
    lang: Option<&str>,
    target: PathBuf,
    rewrite: Option<&str>,
    dry_run: bool,
    cwd: Option<&Path>,
    filters: &super::astgrep::AstFilters<'_>,
) -> Result<String, String> {
    if pattern.trim().is_empty() && filters.kind.is_none_or(|k| k.trim().is_empty()) {
        return Err("empty pattern".into());
    }
    let has_filters = filters.inside.is_some() || filters.has.is_some() || filters.not.is_some() || filters.kind.is_some();
    let Some(langs) = super::astgrep::builtin_langs(lang) else {
        if has_filters {
            return Err(format!("structural filters (`inside`/`has`/`not`/`kind`) require a built-in language; '{}' is not built in", lang.unwrap_or("?")));
        }
        // Not one of the built-in grammars: defer to an installed ast-grep CLI.
        return ast_cli(ws, &rel_of(ws, &target), pattern, lang, rewrite, dry_run);
    };
    let stage_only = dry_run && rewrite.is_some();
    let out = super::astgrep::run(ws, &target, &langs, pattern, rewrite, filters, stage_only)?;
    if out.matches.is_empty()
        && !has_filters
        && lang.is_none_or(|l| l.trim().is_empty())
        && (!target.is_file() || out.files_scanned == 0)
        && cli_available()
    {
        // No hit in the built-in languages; other languages may still match via the CLI.
        let cli = ast_cli(ws, &rel_of(ws, &target), pattern, lang, rewrite, dry_run)?;
        if cli.trim() != "No matches." || out.files_scanned == 0 {
            return Ok(cli);
        }
    }
    if rewrite.is_some() && !dry_run && !out.rewritten.is_empty() {
        return Ok(rewrite_report(ws, &out.rewritten, out.rewritten.iter().map(|r| r.1).sum()));
    }
    if out.matches.is_empty() {
        return Ok(no_match_report(&out));
    }
    let staged_id = if stage_only && !out.staged_ops.is_empty() {
        Some(super::patch::stage_ops(cwd, out.staged_ops))
    } else {
        None
    };
    Ok(match_report(&out.matches, stage_only, staged_id.as_deref()))
}

/// `No matches` with what was searched, and why the pattern itself may be the problem.
fn no_match_report(out: &super::astgrep::Outcome) -> String {
    let langs = out.langs_tried.join(", ");
    let mut s = if out.files_scanned == 0 {
        format!("No matches (scanned 0 file(s); no {langs} files under that path).")
    } else {
        format!("No matches (scanned {} file(s) in {langs}).", out.files_scanned)
    };
    for w in &out.pattern_syntax_warnings {
        s.push('\n');
        s.push_str(w);
    }
    s
}

fn match_report(matches: &[(String, usize, String)], dry_run: bool, staged_id: Option<&str>) -> String {
    if matches.is_empty() {
        return "No matches.".into();
    }
    let budget = super::util::output_budget();
    let mut res = if dry_run {
        format!("{} match(es) (dry run, nothing written):\n", matches.len())
    } else {
        format!("{} match(es):\n", matches.len())
    };
    let mut shown = 0usize;
    for (idx, (f, l, t)) in matches.iter().take(60).enumerate() {
        let shown_txt: String = t.trim().chars().take(160).collect();
        let line = if staged_id.is_some() {
            format!("[#{}] {f}:{l}#{}| {shown_txt}\n", idx + 1, line_hash(t))
        } else {
            format!("{f}:{l}#{}| {shown_txt}\n", line_hash(t))
        };
        if shown > 0 && res.len() + line.len() + 200 > budget {
            break;
        }
        res.push_str(&line);
        shown += 1;
    }
    if matches.len() > shown {
        res.push_str(&format!("…[{} more]\n", matches.len() - shown));
    }
    if let Some(pid) = staged_id {
        res.push_str(&format!(
            "Staged rewrite as patch_id \"{pid}\". Apply all with: apply {{\"patch_id\": \"{pid}\"}} (or skip matches with: apply {{\"patch_id\": \"{pid}\", \"drop\": [1]}})\n"
        ));
    }
    res
}

fn rewrite_report(ws: &Path, per_file: &[(String, usize)], total: usize) -> String {
    let mut res = format!("Rewrote {} match(es) in {} file(s):\n", total, per_file.len());
    for (f, n) in per_file.iter().take(40) {
        res.push_str(&format!("  {f} ({n})\n"));
    }
    for (f, _) in per_file.iter().take(40) {
        if let Ok(text) = std::fs::read_to_string(ws.join(f)) {
            if let Some(errs) = syntax_errors(lang_for(f), &text) {
                if let Some((row, m)) = errs.first() {
                    let line = text.lines().nth(*row).unwrap_or("");
                    res.push_str(&format!(
                        "⚠ {f} has a syntax error at {}#{}: {m}\n",
                        row + 1,
                        line_hash(line)
                    ));
                }
            }
        }
    }
    res
}

fn cli_available() -> bool {
    command("ast-grep")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// External `ast-grep` CLI, for languages without a built-in grammar.
fn ast_cli(
    ws: &Path,
    target: &str,
    pattern: &str,
    lang: Option<&str>,
    rewrite: Option<&str>,
    dry_run: bool,
) -> Result<String, String> {
    if !cli_available() {
        return Err(format!(
            "language '{}' is not built in (built in: rust, typescript, tsx, javascript, python, go, json, csharp, java, c, cpp, ruby, php, kotlin, bash); \
             install the ast-grep CLI for others (npm i -g @ast-grep/cli)",
            lang.unwrap_or("?")
        ));
    }
    let target = if target.is_empty() { "." } else { target };
    let build = |json: bool, update: bool| {
        let mut c = command("ast-grep");
        // `--opt=value` and `--` keep a pattern, rewrite or path starting with `-` from being
        // read as a flag.
        c.arg("run").arg(format!("--pattern={pattern}"));
        if let Some(l) = lang.filter(|l| !l.is_empty()) {
            c.arg(format!("--lang={l}"));
        }
        if let Some(r) = rewrite {
            c.arg(format!("--rewrite={r}"));
        }
        if json {
            c.arg("--json=stream");
        }
        if update {
            c.arg("-U");
        }
        c.arg("--").arg(target).current_dir(ws);
        c
    };
    let out = run_capture(build(true, false), Duration::from_secs(60))?;
    // ast-grep exits 1 with empty output when nothing matched; that is not a failure.
    if out.code != 0
        && out.stdout.trim().is_empty()
        && !out.stderr.trim().is_empty()
        && !out.stderr.contains("No matches")
    {
        return Err(format!(
            "ast-grep failed: {}",
            out.stderr.trim().chars().take(400).collect::<String>()
        ));
    }
    let mut matches: Vec<(String, usize, String)> = Vec::new();
    for l in out.stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        let file = v["file"].as_str().unwrap_or("").replace('\\', "/");
        let file = file.trim_start_matches("./").to_string();
        let line = v["range"]["start"]["line"].as_u64().unwrap_or(0) as usize + 1;
        let first = v["lines"]
            .as_str()
            .or_else(|| v["text"].as_str())
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        matches.push((file, line, first));
    }
    if matches.is_empty() || rewrite.is_none() || dry_run {
        return Ok(match_report(&matches, dry_run && rewrite.is_some(), None));
    }
    let applied = run_capture(build(false, true), Duration::from_secs(120))?;
    if applied.code != 0 {
        return Err(format!(
            "ast-grep rewrite failed: {}",
            applied.stderr.trim().chars().take(400).collect::<String>()
        ));
    }
    let mut per_file: Vec<(String, usize)> = Vec::new();
    for (f, _, _) in &matches {
        match per_file.iter_mut().find(|(n, _)| n == f) {
            Some(e) => e.1 += 1,
            None => per_file.push((f.clone(), 1)),
        }
    }
    Ok(rewrite_report(ws, &per_file, matches.len()))
}

/// Selector shorthand shared by `edit` and every entry of `edits`: `at` is an alias of `start`, and
/// `start` may carry the op and target kind inline, the same words `apply` headers use:
/// `delete 12#ab..15#cd`, `after 12`, `before 12#ab`, `symbol Foo::bar`, `delete symbol Foo`.
/// An explicit `op` always wins. Parameter aliases (`file_path`, `new_string`, ...) are applied too.
pub(crate) fn canon_edit(v: &Value) -> Value {
    let mut map = match super::with_aliases("edit", v) {
        Value::Object(m) => m,
        other => return other,
    };
    let at = map.remove("at");
    if map.get("start").is_none_or(Value::is_null) {
        if let Some(a) = at.filter(|a| !a.is_null()) {
            map.insert("start".into(), a);
        }
    }
    let Some(sel) = map.get("start").and_then(Value::as_str).map(|s| s.trim().to_string()) else {
        return Value::Object(map);
    };
    if super::patch_parse::parse_edge(&sel).is_some() {
        return Value::Object(map);
    }
    let re = lazy_re!(r"^(?i:(delete|after|before|replace|insert_after|insert_before)\s+)?(?i:(symbol)\s+)?(\S.*)$");
    if let Some(c) = re.captures(&sel) {
        let kw = c.get(1).map(|m| m.as_str().to_ascii_lowercase());
        let is_symbol = c.get(2).is_some();
        if kw.is_some() || is_symbol {
            if let Some(kw) = kw {
                let op = match kw.as_str() {
                    "delete" => "delete",
                    "after" | "insert_after" => "insert_after",
                    "before" | "insert_before" => "insert_before",
                    _ => "replace",
                };
                if map.get("op").is_none_or(Value::is_null) {
                    map.insert("op".into(), Value::String(op.into()));
                }
            }
            let rest = Value::String(c[3].trim().to_string());
            if is_symbol {
                map.remove("start");
                map.insert("symbol".into(), rest);
            } else {
                map.insert("start".into(), rest);
            }
        }
    }
    Value::Object(map)
}

enum OldHit {
    None,
    /// 0-based rows where each occurrence starts.
    Many(Vec<usize>),
    /// The rows to replace and what they become (empty = delete them).
    One { r0: usize, r1: usize, lines: Vec<String> },
}

/// Find the exact text `old` in rows `lo..=hi` of `doc` and work out the rows `new` replaces it in.
/// Unlike a whole-line context match this also handles text from the middle of a line.
fn resolve_old_text(doc: &Doc, old: &str, new: &str, lo: usize, hi: usize) -> OldHit {
    let needle = old.replace("\r\n", "\n");
    let new = new.replace("\r\n", "\n");
    if needle.is_empty() || doc.lines.is_empty() || lo > hi || hi >= doc.lines.len() {
        return OldHit::None;
    }
    let mut hay = String::new();
    let mut starts = Vec::with_capacity(hi - lo + 2);
    for line in &doc.lines[lo..=hi] {
        starts.push(hay.len());
        hay.push_str(line);
        hay.push('\n');
    }
    starts.push(hay.len());
    let row_of = |p: usize| starts.partition_point(|&s| s <= p) - 1;
    let hits: Vec<usize> = hay.match_indices(needle.as_str()).map(|(i, _)| i).collect();
    match hits.as_slice() {
        [] => OldHit::None,
        [p] => {
            let end = p + needle.len();
            let (i0, i1) = (row_of(*p), row_of(end - 1));
            let text = format!("{}{}{}", &hay[starts[i0]..*p], new, &hay[end..starts[i1 + 1]]);
            let lines = if new.trim().is_empty() && text.trim().is_empty() {
                Vec::new()
            } else {
                text.strip_suffix('\n').unwrap_or(&text).split('\n').map(str::to_string).collect()
            };
            OldHit::One { r0: lo + i0, r1: lo + i1, lines }
        }
        many => OldHit::Many(many.iter().map(|p| lo + row_of(*p)).collect()),
    }
}

/// `edit {old_text, new_text}` matched more than once: say where, so the retry can scope it.
pub(crate) fn with_match_anchors(ws: &Path, path: &str, cwd: Option<&Path>, old: &str, err: String) -> String {
    if !err.starts_with("expected 1 occurrence(s), found") {
        return err;
    }
    let Ok((_, _, doc, _)) = read_doc_smart(ws, path, cwd) else { return err };
    match resolve_old_text(&doc, old, "", 0, doc.lines.len().saturating_sub(1)) {
        OldHit::Many(rows) => format!("{err}\n{}", many_hint(&doc, &rows)),
        _ => err,
    }
}

fn many_hint(doc: &Doc, rows: &[usize]) -> String {
    let shown: Vec<String> = rows.iter().take(6).map(|r| doc.anchor(*r)).collect();
    format!(
        "old_text starts at {}{}. Add surrounding text, or scope it: pass `start` (a line range around the one you mean, e.g. \"{}..{}\") or `symbol` together with `old_text`.",
        shown.join(", "),
        if rows.len() > 6 { format!(" (+{} more)", rows.len() - 6) } else { String::new() },
        shown[0],
        doc.anchor((rows[0] + 3).min(doc.lines.len() - 1))
    )
}

/// `edit {path, patch}`: a patch given without the `*** Update File:` envelope is wrapped for `path`.
/// Hunks may use plain line numbers and need no `+` prefix (see `apply`).
#[allow(dead_code)]
pub fn patch_edit(ws: &Path, path: &str, patch: &str, cwd: Option<&Path>) -> Result<String, String> {
    patch_edit_opts(ws, path, patch, cwd, false)
}

pub fn patch_edit_opts(ws: &Path, path: &str, patch: &str, cwd: Option<&Path>, partial: bool) -> Result<String, String> {
    let has_envelope = patch.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("*** Begin Patch")
            || t.starts_with("*** Update File:")
            || t.starts_with("*** Add File:")
            || t.starts_with("*** Delete File:")
    });
    let full = if has_envelope {
        patch.to_string()
    } else if path.trim().is_empty() {
        return Err("`patch` needs `path` (or `*** Update File: <path>` in the patch)".into());
    } else {
        format!("*** Begin Patch\n*** Update File: {}\n{}\n*** End Patch\n", path.trim(), patch.trim_end_matches('\n'))
    };
    apply_patch_opts(ws, &full, cwd, false, partial)
}

/// Several edits in a single atomic call, lowered directly into `FileOp` structs (no V4A string
/// round-trip) so every entry is validated in one pass and valid entries stage under a `patch_id`
/// if any entry fails. Every anchor refers to the file as it is now.
pub fn edit_batch(ws: &Path, path: &str, edits: &[serde_json::Value], cwd: Option<&Path>) -> Result<String, String> {
    edit_batch_opts(ws, path, edits, cwd, false)
}

pub fn edit_batch_opts(
    ws: &Path,
    path: &str,
    edits: &[serde_json::Value],
    cwd: Option<&Path>,
    partial: bool,
) -> Result<String, String> {
    if edits.is_empty() {
        return Err("`edits` is empty".into());
    }
    let edits: Vec<Value> = edits.iter().map(canon_edit).collect();
    // Group entries per file (first-appearance order) so each file is one `FileOp::Update`.
    let mut files: Vec<(String, Vec<(usize, &serde_json::Value)>)> = Vec::new();
    let mut missing_path_errs: Vec<String> = Vec::new();
    for (i, e) in edits.iter().enumerate() {
        let p = e.get("path").and_then(|v| v.as_str()).filter(|p| !p.trim().is_empty()).unwrap_or(path).trim();
        if p.is_empty() {
            missing_path_errs.push(format!("edits[{}]: missing `path` (pass it per edit or once at the top)", i + 1));
            continue;
        }
        match files.iter_mut().find(|(f, _)| f == p) {
            Some((_, list)) => list.push((i + 1, e)),
            None => files.push((p.to_string(), vec![(i + 1, e)])),
        }
    }
    if !missing_path_errs.is_empty() {
        return Err(missing_path_errs.join("\n"));
    }

    const NEW_KEYS: [&str; 5] = ["new_text", "new_string", "newString", "content", "text"];
    const OLD_KEYS: [&str; 4] = ["old_text", "old_string", "oldString", "old"];
    let to_lines = |text: &str| -> Vec<String> {
        if text.is_empty() {
            return Vec::new();
        }
        text.replace("\r\n", "\n")
            .trim_end_matches('\n')
            .split('\n')
            .map(str::to_string)
            .collect()
    };

    let mut ops: Vec<FileOp> = Vec::with_capacity(files.len());
    for (file, list) in &files {
        let loaded = read_doc_smart(ws, file, cwd).ok();
        let written: Vec<(usize, &str)> = list
            .iter()
            .filter_map(|(n, e)| NEW_KEYS.iter().find_map(|k| e.get(*k).and_then(|v| v.as_str())).map(|t| (*n, t)))
            .collect();
        let mut hunks: Vec<Hunk> = Vec::with_capacity(list.len());
        for &(n, e) in list {
            let get = |ks: &[&str]| ks.iter().find_map(|k| e.get(*k).and_then(|v| v.as_str()));
            let text = get(&NEW_KEYS).unwrap_or("");
            let op = get(&["op"]).unwrap_or("replace");
            let invalid = |reason: String| Hunk::Invalid { header: format!("edits[{n}]"), reason };

            // `old_text`: exact text replaced with `new_text`, no anchors; `start`/`symbol` beside it
            // only narrow where it is searched.
            if let Some(old) = get(&OLD_KEYS) {
                if old.trim().is_empty() {
                    hunks.push(invalid(format!("edits[{n}]: old_text is empty")));
                    continue;
                }
                if let Some((full, rel, doc)) = loaded.as_ref().map(|(full, rel, doc, _)| (full, rel, doc)).filter(|(_, _, d)| !d.lines.is_empty()) {
                    let all = (0, doc.lines.len() - 1);
                    let scoped: Result<(usize, usize, String), String> = if let Some(st) = get(&["start"]) {
                        let (a, b) = split_range(st, get(&["end"]));
                        parse_anchor_raw_in_doc(doc, rel, &a).and_then(|s| {
                            let en = match &b {
                                Some(b) => parse_anchor_raw_in_doc(doc, rel, b)?,
                                None => s.clone(),
                            };
                            super::journal::locate_any(full, doc, rel, &s, &en)
                                .map(|(r0, r1)| (r0, r1, format!(" within lines {}..{}", r0 + 1, r1 + 1)))
                        })
                    } else if let Some(sym) = get(&["symbol"]) {
                        lang_for(rel)
                            .filter(|l| *l != Lang::Json)
                            .ok_or_else(|| format!("no symbol support for {rel}"))
                            .and_then(|lang| {
                                let syms = symbols(lang, &doc.to_text());
                                find_symbol(&syms, sym)
                                    .map(|s| (s.start, s.end, format!(" within symbol {}", sym.trim())))
                            })
                    } else {
                        Ok((all.0, all.1, String::new()))
                    };
                    let (lo, hi, scope) = match scoped {
                        Ok(x) => x,
                        Err(err) => {
                            hunks.push(invalid(format!("edits[{n}]: {err}")));
                            continue;
                        }
                    };
                    match resolve_old_text(doc, old, text, lo, hi) {
                        OldHit::One { r0, r1, lines } => {
                            let s_anc = (r0 + 1, line_hash(&doc.lines[r0]), None);
                            let e_anc = (r1 + 1, line_hash(&doc.lines[r1]), None);
                            let range = if r0 == r1 { doc.anchor(r0) } else { format!("{}..{}", doc.anchor(r0), doc.anchor(r1)) };
                            if lines.is_empty() {
                                hunks.push(Hunk::Anchored {
                                    kind: AnchorKind::Delete,
                                    start: s_anc,
                                    end: e_anc,
                                    new: Vec::new(),
                                    header: format!("@@ delete {range}"),
                                });
                            } else {
                                hunks.push(Hunk::Anchored {
                                    kind: AnchorKind::Replace,
                                    start: s_anc,
                                    end: e_anc,
                                    new: lines,
                                    header: format!("@@ {range}"),
                                });
                            }
                            continue;
                        }
                        OldHit::Many(rows) => {
                            hunks.push(invalid(format!(
                                "edits[{n}]: old_text occurs {} times{scope} in {file}. {}",
                                rows.len(),
                                many_hint(doc, &rows)
                            )));
                            continue;
                        }
                        OldHit::None => {}
                    }
                    // No exact hit: a whole-line match that ignores indentation is still fine (the
                    // patch engine re-indents `new_text`); otherwise record the precise error.
                    let old_lines: Vec<String> = old.replace("\r\n", "\n").trim_end_matches('\n').split('\n').map(str::to_string).collect();
                    let loose = if scope.is_empty() { seek_lines(&doc.lines, &old_lines, 0, false) } else { Ok(None) };
                    match loose {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            let needle = old.trim();
                            let overlap = written
                                .iter()
                                .find(|(j, t)| *j < n && t.contains(needle))
                                .map(|(j, _)| format!(" That text is written by edits[{j}]: every entry refers to the file as it is now, so merge the two into one edit."))
                                .unwrap_or_default();
                            hunks.push(invalid(format!(
                                "edits[{n}]: old_text not found{scope} in {file}.{overlap}{}",
                                if scope.is_empty() { closest_hint(doc, &old_lines) } else { String::new() }
                            )));
                            continue;
                        }
                        Err(e) => {
                            hunks.push(invalid(format!("edits[{n}]: old_text {e}")));
                            continue;
                        }
                    }
                }
                let mut body: Vec<(u8, String)> = old
                    .replace("\r\n", "\n")
                    .trim_end_matches('\n')
                    .split('\n')
                    .map(|l| (b'-', l.to_string()))
                    .collect();
                if !text.is_empty() {
                    body.extend(to_lines(text).into_iter().map(|l| (b'+', l)));
                }
                hunks.push(Hunk::Context { ctx: None, body, eof: false, header: "@@".into() });
                continue;
            }

            // `symbol`: a whole declaration by name, no anchors.
            if get(&["start"]).is_none() {
                if let Some(sym) = get(&["symbol"]) {
                    let kind = match op {
                        "replace" => AnchorKind::Replace,
                        "delete" => AnchorKind::Delete,
                        "insert_after" => AnchorKind::After,
                        "insert_before" => AnchorKind::Before,
                        other => {
                            hunks.push(invalid(format!(
                                "edits[{n}]: unknown op `{other}` (replace, insert_after, insert_before, delete)"
                            )));
                            continue;
                        }
                    };
                    if kind != AnchorKind::Delete && text.is_empty() {
                        hunks.push(invalid(format!(
                            "edits[{n}]: new_text is empty (use op `delete` to remove the symbol)"
                        )));
                        continue;
                    }
                    let head = match kind {
                        AnchorKind::Replace => "symbol",
                        AnchorKind::Delete => "delete symbol",
                        AnchorKind::After => "after symbol",
                        AnchorKind::Before => "before symbol",
                    };
                    hunks.push(Hunk::Symbol {
                        kind,
                        name: sym.trim().to_string(),
                        new: if kind == AnchorKind::Delete { Vec::new() } else { to_lines(text) },
                        header: format!("@@ {head} {}", sym.trim()),
                    });
                    continue;
                }
            }

            let Some(start) = get(&["start"]) else {
                hunks.push(invalid(format!("edits[{n}]: needs `start`/`at` (anchor), `old_text`, or `symbol`")));
                continue;
            };
            // `start: "top" | "bottom" | "imports"` inserts there whatever the op says (except delete).
            if let Some(at) = parse_edge(start) {
                if text.is_empty() || op == "delete" {
                    hunks.push(invalid(format!("edits[{n}]: `{start}` inserts lines; pass new_text (delete needs anchors)")));
                    continue;
                }
                hunks.push(Hunk::Edge {
                    at,
                    new: to_lines(text),
                    header: format!("@@ {}", start.trim()),
                });
                continue;
            }

            let (a, b) = split_range(start, get(&["end"]));
            let range = match &b {
                Some(b) => format!("{a}..{b}"),
                None => a.clone(),
            };
            let kind = match op {
                "replace" => {
                    if text.is_empty() {
                        hunks.push(invalid(format!("edits[{n}]: new_text is empty (use op `delete` to remove lines)")));
                        continue;
                    }
                    AnchorKind::Replace
                }
                "delete" => AnchorKind::Delete,
                "insert_after" | "insert_before" if text.is_empty() => {
                    hunks.push(invalid(format!("edits[{n}]: new_text is empty")));
                    continue;
                }
                "insert_after" => AnchorKind::After,
                "insert_before" => AnchorKind::Before,
                other => {
                    hunks.push(invalid(format!(
                        "edits[{n}]: unknown op `{other}` (replace, insert_after, insert_before, delete)"
                    )));
                    continue;
                }
            };
            let (s_str, e_str, header) = match kind {
                AnchorKind::After => {
                    let target = b.as_deref().unwrap_or(&a);
                    (target, target, format!("@@ after {target}"))
                }
                AnchorKind::Before => (a.as_str(), a.as_str(), format!("@@ before {a}")),
                AnchorKind::Delete => (a.as_str(), b.as_deref().unwrap_or(&a), format!("@@ delete {range}")),
                AnchorKind::Replace => (a.as_str(), b.as_deref().unwrap_or(&a), format!("@@ {range}")),
            };
            match (super::doc::parse_anchor_rev(s_str), super::doc::parse_anchor_rev(e_str)) {
                (Ok(s_anc), Ok(e_anc)) => {
                    hunks.push(Hunk::Anchored {
                        kind,
                        start: s_anc,
                        end: e_anc,
                        new: if kind == AnchorKind::Delete { Vec::new() } else { to_lines(text) },
                        header,
                    });
                }
                _ => {
                    hunks.push(Hunk::BadAnchor { raw: range, header });
                }
            }
        }
        ops.push(FileOp::Update { path: file.clone(), move_to: None, hunks });
    }

    let single = files.len() == 1;
    apply_ops(ws, ops, cwd, false, partial).map_err(|e| {
        let e = if single { name_overlapping_edits(&e, &files[0].1) } else { e };
        format!("{e}\n(no edits were applied)")
    })
}

/// `hunks 2 and 3 touch the same lines` -> also say which `edits[..]` entries those are.
fn name_overlapping_edits(err: &str, list: &[(usize, &Value)]) -> String {
    let re = lazy_re!(r"hunks (\d+) and (\d+) touch the same lines");
    let Some(c) = re.captures(err) else { return err.to_string() };
    let entry = |h: &str| h.parse::<usize>().ok().and_then(|h| list.get(h.checked_sub(1)?)).map(|(n, _)| *n);
    match (entry(&c[1]), entry(&c[2])) {
        (Some(a), Some(b)) => format!("{err}\n(edits[{a}] and edits[{b}] overlap: merge them into one edit; all entries refer to the file as it is now)"),
        _ => err.to_string(),
    }
}

/// Fresh `N#hh` anchors for `new_text` after an anchor-free (`old_text`) replace, so a caller that
/// never viewed the file can keep editing by anchor without a re-read.
pub(crate) fn anchors_after_replace(ws: &Path, path: &str, cwd: Option<&Path>, new_text: &str) -> Option<String> {
    let new_lines = text_to_lines(new_text);
    let k = new_lines.len();
    if k == 0 || new_text.trim().is_empty() {
        return None;
    }
    let (_, _, doc, _) = read_doc_smart(ws, path, cwd).ok()?;
    let a = (0..=doc.lines.len().checked_sub(k)?).find(|&i| doc.lines[i..i + k] == new_lines[..])?;
    let b = a + k - 1;
    let head = if a == b {
        format!("New anchor: {}.", doc.anchor(a))
    } else {
        format!("New anchors: {}..{}.", doc.anchor(a), doc.anchor(b))
    };
    if k > 12 {
        return Some(head);
    }
    let last = doc.lines.len() - 1;
    Some(format!("{head}\n{}", doc.hashlines(a.saturating_sub(2), (b + 2).min(last)).trim_end()))
}
