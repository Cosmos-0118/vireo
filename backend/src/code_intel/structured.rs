//! Structured (JSON) variants of the read ops, for `run` scripts (`vx.json.*`). They share the
//! engines of the text ops, so a script sees exactly what the tools would have printed, but as data
//! (no regexes over rendered text). Every line a result names is journaled as shown, so plain line
//! numbers taken from these results are valid `edit` anchors later in the same script.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use super::doc::read_doc_ext;
use super::journal;
use super::search::{search_json, SearchOpts};
use super::symbols::{lang_for, qualified, repo_map_json, symbols};
use super::util::{is_external_note, output_budget};
use super::view::{resolve_target, split_view_spec, MAX_SCRIPT_VIEW_LINES};
use super::xref::xref_json;
use super::{allow_outside, git_opts, globs_from, s, with_aliases};

/// Ops that have a structured form.
pub const JSON_OPS: &[&str] = &["search", "xref", "outline", "view", "map", "git"];

/// One structured read. Shapes (all objects):
/// - `search`: `{hits: [{file, rev, line, text}], truncated}`, or with `files_only` `{files: [{file, count}], truncated}`
/// - `xref`: `def` `{defs: [{file, line, end, kind, name, sig}]}`; `refs`/`callers` `{hits: [{file, rev, line, role, fn, text}], truncated}`;
///   `callees` `{calls, types, text}`; `impact` `{callers, tests, suggested_cmd, text}`
/// - `outline`: `{path, rev, symbols: [{name, qualified, kind, container, start, end, depth, sig}]}`
/// - `view`: `{path, rev, total_lines, start_line, end_line, truncated, lines: [{line, text}]}`
/// - `map`: `{files: [{file, symbols}], truncated}`
/// - `git`: `status` `{branch, entries: [{status, path}]}`; `log` `{commits: [{hash, subject}]}`;
///   `diff` with `stat` `{files: [{file, changes}]}`; anything else `{text}`
pub fn run_op_json(ws: &Path, op: &str, a: &Value) -> Result<Value, String> {
    let a = &with_aliases(op, a);
    let cwd = s(a, "cwd").map(PathBuf::from);
    let cwd = cwd.as_deref();
    let need = |k: &str| s(a, k).ok_or_else(|| format!("missing `{k}`"));
    match op {
        "search" => {
            let opts = SearchOpts {
                globs: globs_from(a),
                path: s(a, "path").map(str::to_string),
                cwd: cwd.map(Path::to_path_buf),
                literal: a["literal"].as_bool().unwrap_or(false),
                ignore_case: a["ignore_case"].as_bool().unwrap_or(false),
                context: 0,
                files_only: a["files_only"].as_bool().unwrap_or(false),
                limit: a["limit"].as_u64().unwrap_or(80) as usize,
                hashes: false,
                allow_outside: allow_outside(a),
            };
            search_json(ws, need("query")?, &opts)
        }
        "xref" => xref_json(
            ws,
            need("symbol")?,
            s(a, "mode").unwrap_or("refs"),
            s(a, "path"),
            cwd,
            a["limit"].as_u64().unwrap_or(80) as usize,
        ),
        "outline" => outline_json(ws, need("path")?, cwd, allow_outside(a)),
        "view" => view_json(ws, a, cwd),
        "map" => repo_map_json(ws, s(a, "query"), s(a, "dir"), a["limit"].as_u64().unwrap_or(60) as usize),
        "git" => super::git::git_json(ws, s(a, "action").unwrap_or("status"), &git_opts(a), cwd),
        other => Err(format!("`{other}` has no structured form (vx.json supports {})", JSON_OPS.join("|"))),
    }
}

fn outline_json(ws: &Path, path: &str, cwd: Option<&Path>, outside: bool) -> Result<Value, String> {
    let (full, rel, doc, note) = read_doc_ext(ws, path, cwd, outside)?;
    let lang = lang_for(&rel).ok_or_else(|| format!("no outline for {rel}: unsupported language"))?;
    let syms = symbols(lang, &doc.to_text());
    let external = note.as_deref().is_some_and(is_external_note);
    let rows: Vec<usize> = syms.iter().map(|s| s.start).collect();
    let rev = if external { None } else { journal::note_shown(&full, &doc, &rows) }.unwrap_or(0);
    let list: Vec<Value> = syms
        .iter()
        .map(|s| {
            json!({
                "name": s.name, "qualified": qualified(s), "kind": s.kind, "container": s.container,
                "start": s.start + 1, "end": s.end + 1, "depth": s.depth, "sig": s.sig,
            })
        })
        .collect();
    Ok(json!({ "path": rel, "rev": rev, "symbols": list }))
}

/// Lines of a file (whole, `target` = `A..B` | symbol | `@line`, or native `offset`/`limit`),
/// capped at [`MAX_SCRIPT_VIEW_LINES`] lines and the working byte budget.
fn view_json(ws: &Path, a: &Value, cwd: Option<&Path>) -> Result<Value, String> {
    let (path, inline) = split_view_spec(s(a, "path").ok_or("missing `path`")?);
    let range = match (s(a, "target"), a["offset"].as_u64()) {
        (None, Some(off)) => {
            let start = off.max(1);
            Some(match a["limit"].as_u64().filter(|l| *l > 0) {
                Some(l) => format!("{start}..{}", start + l - 1),
                None => format!("{start}.."),
            })
        }
        _ => None,
    };
    let target = range.as_deref().or_else(|| s(a, "target")).or(inline).map(str::trim).filter(|t| !t.is_empty());
    if target.is_some_and(|t| t.contains(',')) {
        return Err("vx.json.view takes one range or symbol (call it once per range)".into());
    }
    let (full, rel, doc, note) = read_doc_ext(ws, path, cwd, allow_outside(a))?;
    let total = doc.lines.len();
    let (from, to) = match (total, target) {
        (0, _) => (0, 0),
        (_, None) => (0, total - 1),
        (_, Some(t)) => {
            let (a0, b0, _) = resolve_target(&rel, &doc, t)?;
            (a0, b0)
        }
    };
    let budget = output_budget();
    let mut bytes = 0usize;
    let mut rows: Vec<usize> = Vec::new();
    let mut lines: Vec<Value> = Vec::new();
    if total > 0 {
        for i in from..=to {
            let text: String = doc.lines[i].chars().take(2_000).collect();
            if lines.len() >= MAX_SCRIPT_VIEW_LINES || (!lines.is_empty() && bytes + text.len() + 24 > budget) {
                break;
            }
            bytes += text.len() + 24;
            rows.push(i);
            lines.push(json!({ "line": i + 1, "text": text }));
        }
    }
    let external = note.as_deref().is_some_and(is_external_note);
    let rev = if external { None } else { journal::note_shown(&full, &doc, &rows) }.unwrap_or(0);
    let shown = lines.len();
    Ok(json!({
        "path": rel,
        "rev": rev,
        "total_lines": total,
        "start_line": if total == 0 { 0 } else { from + 1 },
        "end_line": if shown == 0 { 0 } else { from + shown },
        "truncated": total > 0 && shown < to - from + 1,
        "lines": lines,
    }))
}
