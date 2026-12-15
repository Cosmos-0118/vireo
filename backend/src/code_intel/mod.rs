//! Token-lean code intelligence shared by Vireo's built-in agent and the `vx` CLI / MCP server.
//!
//! Pure, synchronous and free of axum/tauri types so the `vx` binary can include it directly.
//!
//! Modules:
//! - [`util`]    – process runner & smart monorepo-aware workspace path resolution
//! - [`doc`]     – hashline document model, anchor parsing/relocation, instant typo snippets
//! - [`symbols`] – tree-sitter languages, syntax validation, outline, repo map, symbol edits
//! - [`view`]    – anchored file viewing (single/multi-range & multi-file batch specs)
//! - [`search`]  – anchor-producing search with smart glob/path recovery, `-C`, `-F`, `-l`
//! - [`edit`]    – anchor edits, file creation, atomic multi-file literal/regex `replace`, `ast`
//! - [`patch`]   – atomic multi-file/multi-hunk V4A + hashline-anchored `apply`
//! - [`check`]   – build/test runner with anchored diagnostics, rustc notes, failing test blocks

macro_rules! lazy_re {
    ($p:expr) => {{
        static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        R.get_or_init(|| regex::Regex::new($p).unwrap())
    }};
}

mod astgrep;
mod check;
mod doc;
mod edit;
mod git;
mod journal;
mod patch;
mod patch_parse;
mod release;
mod replace;
mod search;
#[allow(dead_code)] // structured ops back `vx run` only; the app shares this module
mod structured;
mod symbols;
mod util;
mod view;
mod xref;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod bench;

use patch_parse::parse_edge;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[allow(unused_imports)]
pub use util::{set_mcp_mode, use_bundled_tools, with_output_budget};
#[allow(unused_imports)] // the `vx` bin's `run` uses these; the app shares this module
pub(crate) use util::{is_mcp_mode, output_budget};
#[allow(unused_imports)]
pub use structured::{run_op_json, JSON_OPS};
#[allow(unused_imports)]
pub use check::{check, check_failed, CheckOpts};
#[allow(unused_imports)]
pub use doc::line_hash;
#[allow(unused_imports)]
pub use edit::{ast, create, edit_batch, edit_batch_opts, hashline_edit, patch_edit, patch_edit_opts};
#[allow(unused_imports)]
pub use git::{git_op, is_read_only_git, GitOpts};
#[allow(unused_imports)]
pub use patch::{apply_patch, apply_patch_opts, apply_staged};
#[allow(unused_imports)]
pub use replace::{replace_rules, replace_text, ReplaceOpts};
#[allow(unused_imports)]
pub use search::{search, search_many, SearchOpts};
#[allow(unused_imports)]
pub use symbols::{lang_for, outline, repo_map, symbol_op, symbols, Lang, Sym};
#[allow(unused_imports)]
pub use util::{add_read_dir, resolve, set_path_provider};
#[allow(unused_imports)]
pub use view::{split_view_spec, view, view_many, view_many_with_opts, view_with_opts, ViewOpts};
#[allow(unused_imports)]
pub use xref::xref;

/// Short usage hint injected into external agent CLIs (kept tiny on purpose: this is the whole
/// per-turn "schema" cost of the vx tools).
pub const AGENT_HINT: &str = r##"Vireo `vx`: token-lean code tools (MCP `mcp__vx__*`, load via ToolSearch if deferred; or `vx` on PATH). Prefer them over cat/rg/sed/Python scripts.
- map [query] [--dir D] · outline <file...> · view <file> [Symbol|@line|A..B C..D] (fold:true collapses fn bodies; specs supports `a.rs:10..30`, `b.rs?outline`, `c.rs?fold`) · search <regex> (or `queries: [...]` in parallel) [path] [-g G] [-C N] [-F] [-l]
- xref <symbol> [def|refs|callers|callees|impact] · git [status|diff|blame|log|show|stash] (anchored live lines; `diff stat:true`; stash push/pop/apply/drop mutate) · explore {steps:[...]} (read-only map/search/view/xref/git in 1 call; budget shared fairly, cut steps are named)
- `allow_outside:true` on search/view reads an absolute path outside the workspace (read-only; also `VX_READ_DIRS` / `--allow-dir`); writes never leave the workspace.
- edit <file> A[..B] [--insert-after|--insert-before|--delete]: plain line numbers (and `@rN` revisions or `N#hh` hashes) auto-relocate via session journal! Also {path, old_text, new_text} | {path, symbol, new_text} | {edits:[...], partial?} | {path, patch}
- replace <old> <new> [path] [-g G] [-r] [--dry-run] [--expected N] (MCP: `rules: [{old, new, regex?}]`)
- apply [--file F] [--partial]: atomic multi-file patch. On partial failure, valid hunks stage under `patch_id` — retry only failed hunks with `{patch_id, fix: {"7": "..."}, drop: [...]}`.
- undo [steps] [path] (atomic rollback of last vx edit/apply/replace/ast/create) · symbol · create · ast '<pat>' [inside|has|not|kind] [-r '<rewrite>' [--dry-run stages patch_id]]
- run {script} (`vx run -e '<js>'`): ONE JavaScript program calling vx ops as functions (`vx.search(...)`, `vx.json.xref(...)`, `vx.all([...])`, `await` ok) that returns only what you `return`; use it to chain search → filter → view → edit in a single call
- check [cmd...] (focus:"changed" | test_for:"file|sym" | action:"list"|"cancel") · release [status|preflight|notes|bump|draft|publish|verify|body] (`verify` says pending until CI/the release finishes)
Lines `N|code` in view/search/git are implicitly hash-bound to `@rN` in the session journal, so plain line numbers auto-relocate safely across edits without re-reading. `vx help` has details."##;

fn s<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(|v| v.as_str())
}

fn globs_from(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = args.get("globs").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(g) = item.as_str().filter(|g| !g.trim().is_empty()) {
                out.push(g.to_string());
            }
        }
    }
    if let Some(g) = s(args, "glob").filter(|g| !g.trim().is_empty()) {
        if !out.iter().any(|x| x == g) {
            out.push(g.to_string());
        }
    }
    out
}

/// Single entry point shared by the built-in agent, the `vx` CLI, and the `vx mcp` server.
pub fn run_op(ws: &Path, op: &str, a: &Value) -> Result<String, String> {
    let res = run_op_inner(ws, op, a);
    // Whatever anchors this printed (result or error), the caller may now hold them.
    match &res {
        Ok(out) | Err(out) => journal::note_display(ws, a, out),
    }
    res
}

/// [`run_op`] for one-shot processes (the `vx` CLI): loads the workspace's edit journal from the
/// user cache before the op and saves it after, so anchors printed by an earlier `vx` command
/// still map through the edits made since (as they do inside one long-lived MCP server).
#[allow(dead_code)] // only the `vx` binary calls it; the app shares this module
pub fn run_op_persistent(ws: &Path, op: &str, a: &Value) -> Result<String, String> {
    match journal::persist_file(ws) {
        Some(file) => run_op_persistent_at(ws, &file, op, a),
        None => run_op(ws, op, a),
    }
}

/// Run `f` with the workspace's persisted edit journal loaded, saving it afterwards (see [`run_op_persistent`]).
#[allow(dead_code)] // only the `vx` binary calls it; the app shares this module
pub fn with_persisted_journal<T>(ws: &Path, f: impl FnOnce() -> T) -> T {
    let Some(file) = journal::persist_file(ws) else { return f() };
    journal::load_persisted(&file);
    let out = f();
    journal::save_persisted(&file);
    out
}

pub(crate) fn run_op_persistent_at(ws: &Path, file: &Path, op: &str, a: &Value) -> Result<String, String> {
    journal::load_persisted(file);
    let res = run_op(ws, op, a);
    journal::save_persisted(file);
    res
}

fn run_op_inner(ws: &Path, op: &str, a: &Value) -> Result<String, String> {
    // `edit` also expands the `at` / inline-op selector shorthand (see `edit::canon_edit`).
    let aliased = if op == "edit" { edit::canon_edit(a) } else { with_aliases(op, a) };
    let a = &aliased;
    let need = |k: &str| s(a, k).ok_or_else(|| format!("missing `{k}`"));
    let cwd = s(a, "cwd").map(PathBuf::from);
    match op {
        "outline" => {
            // `specs: [a.rs, b.rs]` outlines several files in one call.
            if let Some(specs) = a.get("specs").and_then(|v| v.as_array()).filter(|l| !l.is_empty()) {
                let mut parts = Vec::new();
                for spec in specs.iter().filter_map(|v| v.as_str()) {
                    let spec = split_view_spec(spec).0;
                    parts.push(
                        symbols::outline_budget_ext(ws, spec, cwd.as_deref(), util::output_budget(), allow_outside(a))
                            .unwrap_or_else(|e| format!("# {spec}: {e}")),
                    );
                }
                return Ok(parts.join("\n"));
            }
            symbols::outline_budget_ext(ws, need("path")?, cwd.as_deref(), util::output_budget(), allow_outside(a))
        }
        "view" => {
            let vopts = ViewOpts {
                fold: a["fold"].as_bool().unwrap_or(false),
                hashes: a["hashes"].as_bool().unwrap_or(false),
                allow_outside: allow_outside(a),
            };
            if let Some(specs) = a.get("specs").and_then(|v| v.as_array()) {
                let list: Vec<String> = specs
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                view_many_with_opts(ws, &list, cwd.as_deref(), vopts)
            } else {
                // Native `Read`-style `offset`/`limit` become a line range.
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
                view_with_opts(ws, need("path")?, range.as_deref().or_else(|| s(a, "target")), cwd.as_deref(), vopts)
            }
        }
        "map" => repo_map(ws, s(a, "query"), s(a, "dir")),
        "search" => {
            let base_opts = SearchOpts {
                globs: globs_from(a),
                path: s(a, "path").map(str::to_string),
                cwd: cwd.clone(),
                literal: a["literal"].as_bool().unwrap_or(false),
                ignore_case: a["ignore_case"].as_bool().unwrap_or(false),
                context: a["context"].as_u64().unwrap_or(0) as usize,
                files_only: a["files_only"].as_bool().unwrap_or(false),
                limit: a["limit"].as_u64().unwrap_or(80) as usize,
                hashes: a["hashes"].as_bool().unwrap_or(false),
                allow_outside: allow_outside(a),
            };
            if let Some(arr) = a.get("queries").and_then(|v| v.as_array()).filter(|l| !l.is_empty()) {
                let mut specs: Vec<(String, SearchOpts)> = Vec::with_capacity(arr.len());
                for (i, item) in arr.iter().enumerate() {
                    if let Some(q) = item.as_str() {
                        specs.push((q.to_string(), base_opts.clone()));
                    } else if let Some(obj) = item.as_object() {
                        let iv = Value::Object(obj.clone());
                        let q = s(&iv, "query")
                            .or_else(|| s(&iv, "pattern"))
                            .ok_or_else(|| format!("queries[{}]: missing `query`", i + 1))?;
                        let mut o = base_opts.clone();
                        if let Some(p) = s(&iv, "path") {
                            o.path = Some(p.to_string());
                        }
                        let g = globs_from(&iv);
                        if !g.is_empty() {
                            o.globs = g;
                        }
                        if let Some(b) = iv["literal"].as_bool() {
                            o.literal = b;
                        }
                        if let Some(b) = iv["ignore_case"].as_bool() {
                            o.ignore_case = b;
                        }
                        if let Some(c) = iv["context"].as_u64() {
                            o.context = c as usize;
                        }
                        if let Some(b) = iv["files_only"].as_bool() {
                            o.files_only = b;
                        }
                        if let Some(l) = iv["limit"].as_u64() {
                            o.limit = l as usize;
                        }
                        if iv["allow_outside"].as_bool().or_else(|| iv["external"].as_bool()) == Some(true) {
                            o.allow_outside = true;
                        }
                        specs.push((q.to_string(), o));
                    } else {
                        return Err(format!("queries[{}]: expected string or object", i + 1));
                    }
                }
                return search_many(ws, &specs);
            }
            search(ws, need("query")?, &base_opts)
        }
        "edit" => {
            let partial = a["partial"].as_bool().unwrap_or(false);
            if let Some(list) = a.get("edits").and_then(|v| v.as_array()) {
                return edit_batch_opts(ws, s(a, "path").unwrap_or(""), list, cwd.as_deref(), partial);
            }
            // Hunks without the `*** Update File:` envelope, for the given `path`.
            if let Some(p) = s(a, "patch").filter(|p| !p.trim().is_empty()) {
                return patch_edit_opts(ws, s(a, "path").unwrap_or(""), p, cwd.as_deref(), partial);
            }
            // `old_text` beside a `symbol` / `start` range only scopes where it is searched.
            if (s(a, "start").is_some_and(|x| parse_edge(x).is_none()) || s(a, "symbol").is_some())
                && ["old_string", "oldString", "old_text", "old"].iter().any(|k| s(a, k).is_some()) {
                    return edit_batch(ws, need("path")?, std::slice::from_ref(a), cwd.as_deref());
                }
            // A symbol name instead of anchors: edit the whole symbol.
            if let (None, Some(sym)) = (s(a, "start"), s(a, "symbol")) {
                let mode = match s(a, "op").unwrap_or("replace") {
                    "replace" | "insert_after" | "delete" => s(a, "op").unwrap_or("replace"),
                    other => return Err(format!("op `{other}` isn't supported with `symbol` (replace, insert_after, delete)")),
                };
                return symbol_op(ws, need("path")?, sym, mode, s(a, "new_text").unwrap_or(""), cwd.as_deref());
            }
            // Native `Edit`-style call (`old_string` + `new_string`, no anchor): exact single replace.
            if s(a, "start").is_none() {
                if let Some(old) = ["old_string", "oldString", "old_text", "old"].iter().find_map(|k| s(a, k)) {
                    let opts = ReplaceOpts {
                        path: Some(need("path")?.to_string()),
                        cwd: cwd.clone(),
                        regex: false,
                        dry_run: false,
                        expected: if a["replace_all"].as_bool().unwrap_or(false) { None } else { Some(1) },
                        ..Default::default()
                    };
                    let msg = replace_text(ws, old, s(a, "new_text").unwrap_or(""), &opts)
                        .map_err(|e| edit::with_match_anchors(ws, need("path").unwrap_or(""), cwd.as_deref(), old, e))?;
                    return Ok(match edit::anchors_after_replace(ws, need("path")?, cwd.as_deref(), s(a, "new_text").unwrap_or("")) {
                        Some(snip) => format!("{msg}\n{snip}"),
                        None => msg,
                    });
                }
            }
            // `top` / `bottom` / `imports` need no anchor: same path as a one-entry batch.
            if s(a, "start").and_then(parse_edge).is_some() {
                return edit_batch(ws, need("path")?, std::slice::from_ref(a), cwd.as_deref());
            }
            hashline_edit(
                ws,
                need("path")?,
                s(a, "op").unwrap_or("replace"),
                need("start")?,
                s(a, "end"),
                s(a, "new_text").unwrap_or(""),
                cwd.as_deref(),
            )
        }
        "replace" => {
            let opts = ReplaceOpts {
                path: s(a, "path").map(str::to_string),
                globs: globs_from(a),
                cwd,
                regex: a["regex"].as_bool().unwrap_or(false),
                dry_run: a["dry_run"].as_bool().unwrap_or(false),
                expected: a["expected"].as_u64().map(|n| n as usize),
                all_files: a["all_files"].as_bool().unwrap_or(false),
            };
            // `rules: [{old, new, regex?}]`: several replacements in one atomic pass.
            if let Some(list) = a.get("rules").and_then(|v| v.as_array()).filter(|l| !l.is_empty()) {
                let mut rules = Vec::with_capacity(list.len());
                for (i, r) in list.iter().enumerate() {
                    let get = |ks: &[&str]| ks.iter().find_map(|k| r.get(*k).and_then(|v| v.as_str()));
                    let old = get(&["old", "old_string", "old_text"]).ok_or_else(|| format!("rules[{}]: missing `old`", i + 1))?;
                    let new = get(&["new", "new_string", "new_text"]).ok_or_else(|| format!("rules[{}]: missing `new`", i + 1))?;
                    rules.push((old.to_string(), new.to_string(), r["regex"].as_bool().unwrap_or(opts.regex)));
                }
                return replace_rules(ws, &rules, &opts);
            }
            replace_text(ws, need("old")?, need("new")?, &opts)
        }
        "symbol" => symbol_op(
            ws,
            need("path")?,
            need("symbol")?,
            s(a, "mode").unwrap_or("read"),
            s(a, "new_code").unwrap_or(""),
            cwd.as_deref(),
        ),
        "create" => create(
            ws,
            need("path")?,
            s(a, "content").unwrap_or(""),
            a["force"].as_bool().unwrap_or(false),
            cwd.as_deref(),
        ),
        "ast" => {
            let filters = astgrep::AstFilters {
                inside: s(a, "inside"),
                has: s(a, "has"),
                not: s(a, "not"),
                kind: s(a, "kind"),
            };
            let pat = s(a, "pattern").unwrap_or("");
            if pat.trim().is_empty() && filters.kind.is_none_or(|k| k.trim().is_empty()) {
                return Err("missing `pattern` (or `kind`)".into());
            }
            edit::ast_with_filters(
                ws,
                pat,
                s(a, "lang"),
                s(a, "path"),
                s(a, "rewrite"),
                a["dry_run"].as_bool().unwrap_or(false),
                cwd.as_deref(),
                &filters,
            )
        }
        "release" => release::run(ws, a),
        "apply" => {
            let dry_run = a["dry_run"].as_bool().unwrap_or(false);
            let partial = a["partial"].as_bool().unwrap_or(false);
            if let Some(pid) = s(a, "patch_id").map(str::trim).filter(|p| !p.is_empty()) {
                let mut fixes: BTreeMap<usize, String> = BTreeMap::new();
                if let Some(obj) = a.get("fix").and_then(|v| v.as_object()) {
                    for (k, v) in obj {
                        let id: usize = k
                            .trim_start_matches('#')
                            .parse()
                            .map_err(|_| format!("invalid hunk id `{k}` in `fix` (expected positive integer)"))?;
                        let txt = v.as_str().ok_or_else(|| format!("fix[{k}] must be a string"))?;
                        fixes.insert(id, txt.to_string());
                    }
                }
                let drops: Vec<usize> = a
                    .get("drop")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_u64().map(|n| n as usize)).collect())
                    .unwrap_or_default();
                return apply_staged(ws, pid, &fixes, &drops, cwd.as_deref(), dry_run, partial);
            }
            apply_patch_opts(ws, need("patch")?, cwd.as_deref(), dry_run, partial)
        }
        "check" => check(
            ws,
            s(a, "cmd"),
            a["timeout"].as_u64().unwrap_or(180),
            CheckOpts {
                raw: a["raw"].as_bool().unwrap_or(false),
                warnings: a["warnings"].as_bool().unwrap_or(false),
                dir: s(a, "dir").map(str::to_string),
                wait: a["wait"].as_u64(),
                job: s(a, "job").map(str::to_string),
                cwd: cwd.clone(),
                action: s(a, "action").map(str::to_string),
                focus: s(a, "focus").map(str::to_string),
                test_for: s(a, "test_for").map(str::to_string),
            },
        ),
        "xref" => xref(
            ws,
            need("symbol")?,
            s(a, "mode").unwrap_or("refs"),
            s(a, "path"),
            cwd.as_deref(),
            a["limit"].as_u64().unwrap_or(80) as usize,
        ),
        "git" => git_op(ws, s(a, "action").unwrap_or("status"), &git_opts(a), cwd.as_deref()),
        "undo" => journal::undo(
            ws,
            a["steps"].as_u64().unwrap_or(1) as usize,
            s(a, "path"),
            cwd.as_deref(),
            a["list"].as_bool().unwrap_or(false),
            a["dry_run"].as_bool().unwrap_or(false),
            a["force"].as_bool().unwrap_or(false),
        ),
        "explore" => run_explore(ws, a, cwd.as_deref()),
        other => Err(format!("unknown op `{other}`")),
    }
}

/// Compound 1-turn read-only exploration: runs `map`, `outline`, `view`, `search`, `xref`, `git`,
/// and read-only `ast` steps concurrently. Every worker gets a generous working budget; the
/// results are then assembled by max-min fair water-filling over their real lengths, so an early
/// large `map` can never starve later `search`/`view` steps and no step is silently dropped.
fn run_explore(ws: &Path, args: &Value, cwd: Option<&Path>) -> Result<String, String> {
    let steps = args
        .get("steps")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "missing non-empty `steps` array".to_string())?;
    if steps.len() > 12 {
        return Err("explore accepts at most 12 steps per call".into());
    }
    let total_budget = util::output_budget();
    let multi = steps.len() > 1;
    let cwd_str = cwd.map(|p| p.to_string_lossy().to_string());

    let results: Vec<(String, Result<String, String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = steps
            .iter()
            .enumerate()
            .map(|(idx, step)| {
                let mut step_val = step.clone();
                if let (Some(c), Some(obj)) = (&cwd_str, step_val.as_object_mut()) {
                    obj.entry("cwd".to_string()).or_insert_with(|| json!(c));
                }
                let raw_op = step_val
                    .get("op")
                    .or_else(|| step_val.get("tool"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let op = if raw_op == "view" && step_val["outline"].as_bool() == Some(true) {
                    "outline".to_string()
                } else {
                    raw_op
                };
                let label = format!("step {} ({})", idx + 1, if op.is_empty() { "?" } else { &op });
                // Working budget: a worker may produce up to the whole budget (assembly shares it
                // fairly); a lone-ish `map` is kept to 3/4 so its siblings always have room.
                let work = if op == "map" && multi { (total_budget * 3 / 4).max(2_500) } else { total_budget };
                scope.spawn(move || {
                    let allowed = matches!(op.as_str(), "map" | "outline" | "view" | "search" | "xref" | "git")
                        || (op == "ast" && step_val.get("rewrite").and_then(|v| v.as_str()).is_none_or(|r| r.is_empty()));
                    if !allowed {
                        return (label, Err(format!("explore only allows read-only ops (map|outline|view|search|xref|git|ast); got `{op}`")));
                    }
                    let res = match op.as_str() {
                        "map" => {
                            let aliased = with_aliases("map", &step_val);
                            symbols::repo_map_budget(ws, s(&aliased, "query"), s(&aliased, "dir"), work)
                        }
                        "outline" => {
                            let aliased = with_aliases("outline", &step_val);
                            match s(&aliased, "path") {
                                Some(p) => symbols::outline_budget_ext(ws, p, cwd, work, allow_outside(&aliased)),
                                None => Err("missing `path`".into()),
                            }
                        }
                        "view" => {
                            let aliased = with_aliases("view", &step_val);
                            let vopts = ViewOpts {
                                fold: aliased["fold"].as_bool().unwrap_or(false),
                                hashes: aliased["hashes"].as_bool().unwrap_or(false),
                                allow_outside: allow_outside(&aliased),
                            };
                            match s(&aliased, "path") {
                                Some(p) => view::view_budget(ws, p, s(&aliased, "target"), cwd, view::MAX_VIEW_LINES, work, vopts),
                                None => run_op_inner(ws, "view", &aliased),
                            }
                        }
                        "search" => {
                            let aliased = with_aliases("search", &step_val);
                            match s(&aliased, "query") {
                                Some(q) => {
                                    let o = SearchOpts {
                                        globs: globs_from(&aliased),
                                        path: s(&aliased, "path").map(str::to_string),
                                        cwd: cwd.map(Path::to_path_buf),
                                        literal: aliased["literal"].as_bool().unwrap_or(false),
                                        ignore_case: aliased["ignore_case"].as_bool().unwrap_or(false),
                                        context: aliased["context"].as_u64().unwrap_or(0) as usize,
                                        files_only: aliased["files_only"].as_bool().unwrap_or(false),
                                        limit: aliased["limit"].as_u64().unwrap_or(40) as usize,
                                        hashes: aliased["hashes"].as_bool().unwrap_or(false),
                                        allow_outside: allow_outside(&aliased),
                                    };
                                    search::search_budget(ws, q, &o, work)
                                }
                                None => Err("missing `query`".into()),
                            }
                        }
                        "xref" => {
                            let aliased = with_aliases("xref", &step_val);
                            match s(&aliased, "symbol") {
                                Some(sym) => xref::xref_budget(
                                    ws,
                                    sym,
                                    s(&aliased, "mode").unwrap_or("refs"),
                                    s(&aliased, "path"),
                                    cwd,
                                    aliased["limit"].as_u64().unwrap_or(40) as usize,
                                    work,
                                ),
                                None => Err("missing `symbol`".into()),
                            }
                        }
                        "git" => {
                            // In a step `op` names the step's operation, so it is not the `subcommand` alias.
                            let mut git_step = step_val.clone();
                            if let Some(o) = git_step.as_object_mut() {
                                o.remove("op");
                            }
                            let aliased = with_aliases("git", &git_step);
                            let action = s(&aliased, "action").unwrap_or("status");
                            if !git::is_read_only_git(action, s(&aliased, "subcommand")) {
                                Err(format!("explore only allows read-only git ops (status|diff|blame|log|show|stash list/show); got `{action}`"))
                            } else {
                                git::git_op_budget(ws, action, &git_opts(&aliased), cwd, work)
                            }
                        }
                        _ => run_op_inner(ws, &op, &step_val),
                    };
                    (label, res)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| ("step".into(), Err("worker panicked".into()))))
            .collect()
    });

    let labels: Vec<String> = results.iter().map(|(l, _)| l.clone()).collect();
    let parts: Vec<(String, String)> = results
        .into_iter()
        .map(|(label, res)| {
            let body = match res {
                Ok(t) => t,
                Err(e) => format!("Error: {e}\n"),
            };
            (format!("=== {label} ===\n"), body)
        })
        .collect();
    let (mut out, clipped) = util::assemble_fair(&parts, total_budget, &|i, shown, all| {
        format!("…[{} truncated: showed {shown}/{all} lines; re-run this step alone or narrow scope]\n", labels[i])
    });
    let mut cut: Vec<usize> = (0..parts.len())
        .filter(|i| clipped.contains(i) || util::looks_truncated(&parts[*i].1))
        .collect();
    cut.sort_unstable();
    if !cut.is_empty() {
        let names: Vec<&str> = cut.iter().map(|i| labels[*i].as_str()).collect();
        out.push_str(&format!(
            "⚠ explore budget cut: {} — re-run cut step(s) individually for full output.\n",
            names.join(", ")
        ));
    }
    Ok(out)
}

/// `allow_outside` (alias `external`): read-only access to absolute paths outside the workspace.
fn allow_outside(a: &Value) -> bool {
    a["allow_outside"].as_bool().or_else(|| a["external"].as_bool()).unwrap_or(false)
}

fn git_opts(a: &Value) -> GitOpts {
    GitOpts {
        path: s(a, "path").map(str::to_string),
        target: s(a, "target").map(str::to_string),
        base: s(a, "base").map(str::to_string),
        staged: a["staged"].as_bool().unwrap_or(false),
        stat: a["stat"].as_bool().unwrap_or(false),
        limit: a["limit"].as_u64().unwrap_or(15) as usize,
        subcommand: s(a, "subcommand").map(str::to_string),
        message: s(a, "message").map(str::to_string),
        include_untracked: a["include_untracked"].as_bool().unwrap_or(false),
    }
}

/// Convenience for callers that want a plain string (errors prefixed with `Error:`).
/// Used by the in-app agent only, not by the `vx` bin.
#[allow(dead_code)]
pub fn run_op_string(ws: &Path, op: &str, a: &Value) -> String {
    match run_op(ws, op, a) {
        Ok(s) => s,
        Err(e) => format!("Error: {e}"),
    }
}

#[allow(dead_code)]
pub fn describe() -> Value {
    json!({ "hint": AGENT_HINT })
}

/// Latest undo transaction id for `ws`; pair with [`undo_since`] to count writes even when the undo stack is full.
#[allow(dead_code)] // only the `vx` bin's `run` calls it; the app shares this module
pub fn undo_mark(ws: &Path) -> usize {
    journal::undo_mark(ws)
}

/// Undoable operations still on `ws`'s stack recorded after `mark`.
#[allow(dead_code)] // only the `vx` bin's `run` calls it; the app shares this module
pub fn undo_since(ws: &Path, mark: usize) -> usize {
    journal::undo_since(ws, mark)
}

/// Roll back the last `steps` recorded operations (`run { rollback_on_error }`).
#[allow(dead_code)]
pub fn undo_steps(ws: &Path, steps: usize, cwd: Option<&Path>) -> Result<String, String> {
    journal::undo(ws, steps, None, cwd, false, false, false)
}

/// Accepts the parameter names other agents' tools use (Claude Code, OpenCode, Cursor, ...) so a
/// first call with a familiar name works. A canonical name always wins when both are given.
fn with_aliases(op: &str, a: &Value) -> Value {
    let Some(obj) = a.as_object() else { return a.clone() };
    let table: &[(&str, &[&str])] = match op {
        "outline" => &[("path", &["file_path", "filePath", "file"]), ("allow_outside", &["external"])],
        "view" => &[
            ("path", &["file_path", "filePath", "file"]),
            ("target", &["range", "lines", "symbol"]),
            ("allow_outside", &["external"]),
        ],
        "search" => &[
            ("query", &["pattern", "regex", "q"]),
            ("glob", &["include"]),
            ("path", &["dir", "directory"]),
            ("limit", &["count", "max"]),
            ("allow_outside", &["external"]),
        ],
        "map" => &[("dir", &["path"])],
        "edit" => &[
            ("path", &["file_path", "filePath", "file"]),
            ("new_text", &["new_string", "newString", "new_code", "content", "text", "replacement"]),
            ("op", &["mode"]),
        ],
        "replace" => &[
            ("path", &["file_path", "filePath", "file"]),
            ("old", &["old_string", "oldString", "old_text", "search"]),
            ("new", &["new_string", "newString", "new_text", "replacement"]),
        ],
        "symbol" => &[
            ("path", &["file_path", "filePath", "file"]),
            ("symbol", &["name"]),
            ("mode", &["op"]),
            ("new_code", &["new_text", "new_string", "newString", "content", "text"]),
        ],
        "create" => &[("path", &["file_path", "filePath", "file"]), ("content", &["new_text", "text", "file_text"])],
        "ast" => &[("pattern", &["query"]), ("rewrite", &["replacement"]), ("lang", &["language"])],
        "apply" => &[("patch", &["input", "diff"])],
        "check" => &[("cmd", &["command"])],
        "release" => &[
            ("action", &["command", "subcommand"]),
            ("version", &["bump", "target", "hint"]),
            ("notes_file", &["notes", "file", "notesFile"]),
            ("only", &["files"]),
            ("skip_tests", &["no_tests", "skipTests"]),
            ("dry_run", &["dryRun"]),
            ("no_push", &["noPush"]),
        ],
        "xref" => &[("symbol", &["name", "query"]), ("path", &["file_path", "filePath", "file", "dir"])],
        // `subcommand` is the stash sub-op (list|show|push|pop|apply|drop), not an alias of `action`.
        "git" => &[
            ("action", &["command"]),
            ("path", &["file_path", "filePath", "file"]),
            ("target", &["range", "lines", "symbol"]),
            ("limit", &["count", "n", "max", "max_count"]),
            ("base", &["ref", "commit", "rev", "revision", "branch"]),
            ("subcommand", &["op"]),
        ],
        "undo" => &[("path", &["file_path", "filePath", "file"])],
        _ => &[],
    };
    let mut out = obj.clone();
    for (canon, alts) in table {
        if out.get(*canon).is_none_or(Value::is_null) {
            if let Some(v) = alts.iter().find_map(|k| obj.get(*k).filter(|v| !v.is_null())) {
                out.insert((*canon).to_string(), v.clone());
            }
        }
    }
    Value::Object(out)
}
