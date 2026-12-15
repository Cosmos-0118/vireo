//! Flexible, anchor-producing code search that never drifts to raw `rg`.
//!
//! Features:
//! - Accepts positional/flag `path` scopes AND multiple `--glob` / `-g` filters.
//! - Auto-recovers when a glob or path omits a monorepo prefix (e.g. `--glob "src/**"` or
//!   `--glob "src/components/BranchBar.tsx"` from repo root -> resolves to `**/src/**` or
//!   `frontend/src/components/BranchBar.tsx` with a 1-line note instead of `No files were searched`).
//! - Supports `-F`/`--literal`, `-i`/`--ignore-case`, `-C N`/`--context N` (with anchors!),
//!   `-l`/`--files` (file hit counts), and `--limit N`.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::doc::{line_hash, Doc};
use super::journal;
use super::util::{
    assemble_fair, command, external_note, external_read_target, find_path_candidates, ignored_dir, looks_truncated,
    norm_slashes, output_budget, rel_of, resolve_with_cwd, run_capture, top_level_dirs,
};
use super::view::use_explicit_hashes;

#[derive(Clone, Debug)]
pub struct SearchOpts {
    pub globs: Vec<String>,
    pub path: Option<String>,
    pub cwd: Option<PathBuf>,
    pub literal: bool,
    pub ignore_case: bool,
    pub context: usize,
    pub files_only: bool,
    pub limit: usize,
    pub hashes: bool,
    /// Read-only search of an absolute `path` outside the workspace (`allow_outside` / `external`).
    pub allow_outside: bool,
}

impl Default for SearchOpts {
    fn default() -> Self {
        Self {
            globs: Vec::new(),
            path: None,
            cwd: None,
            literal: false,
            ignore_case: false,
            context: 0,
            files_only: false,
            limit: 80,
            hashes: false,
            allow_outside: false,
        }
    }
}

pub(crate) type Hit = (String, usize, String);

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[') || s.contains('{')
}

fn clean_filter(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s
}

/// Resolved search scope: workspace-relative target paths (empty = whole workspace), active globs,
/// and human-readable notes describing any smart auto-resolution that occurred.
pub(crate) struct ResolvedScope {
    pub targets: Vec<String>,
    pub globs: Vec<String>,
    pub notes: Vec<String>,
    /// Read-only external search root: targets, globs and hit paths are relative to it (not the workspace).
    pub root: Option<PathBuf>,
}

/// Resolve user-supplied `path` and `globs` into concrete workspace targets + globs.
pub(crate) fn resolve_scope(
    ws: &Path,
    path: Option<&str>,
    globs: &[String],
    cwd: Option<&Path>,
    allow_outside: bool,
) -> Result<ResolvedScope, String> {
    let mut root: Option<PathBuf> = None;
    let mut targets: Vec<String> = Vec::new();
    let mut out_globs: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    // Helper: resolve a path-like string (exact cwd -> exact ws -> suffix match in repo).
    let resolve_target = |raw: &str, allow_missing: bool, notes: &mut Vec<String>| -> Result<Vec<String>, String> {
        let cleaned = clean_filter(raw);
        if cleaned.is_empty() {
            return Ok(Vec::new());
        }
        match resolve_with_cwd(ws, cwd, &cleaned) {
            Ok(full) if full.exists() => {
                let rel = rel_of(ws, &full);
                return Ok(vec![if rel == "." { ".".to_string() } else { rel }]);
            }
            // Never swallow a refusal: `..` stays forbidden and an outside path says so.
            Err(e) if e.contains("traversal") || (!allow_missing && e.contains("outside the workspace")) => return Err(e),
            _ => {}
        }
        let cands = find_path_candidates(ws, &cleaned, true, true);
        match cands.len() {
            0 => {
                if allow_missing {
                    Ok(Vec::new())
                } else {
                    let tops = top_level_dirs(ws);
                    let tip = if tops.is_empty() {
                        String::new()
                    } else {
                        format!(" (workspace root dirs: {})", tops.join(", "))
                    };
                    Err(format!("path `{raw}` not found{tip}"))
                }
            }
            1 => {
                notes.push(format!("(resolved `{cleaned}` -> `{}`)", cands[0]));
                Ok(cands)
            }
            2..=8 => {
                notes.push(format!("(matched `{cleaned}` across: {})", cands.join(", ")));
                Ok(cands)
            }
            _ => {
                let shown: Vec<&str> = cands.iter().take(6).map(String::as_str).collect();
                Err(format!(
                    "path `{raw}` matches {} places ({}, ...); pass a more specific prefix",
                    cands.len(),
                    shown.join(", ")
                ))
            }
        }
    };

    if let Some(p) = path.map(str::trim).filter(|p| !p.is_empty()) {
        if let Some(ext) = external_read_target(ws, p, allow_outside)? {
            notes.push(external_note(&ext));
            if ext.is_dir() {
                root = Some(ext);
            } else {
                root = ext.parent().map(Path::to_path_buf);
                targets.extend(ext.file_name().map(|n| n.to_string_lossy().to_string()));
            }
        } else {
            targets.extend(resolve_target(p, false, &mut notes)?);
        }
    }

    let cwd_rel: Option<String> = cwd.and_then(|c| {
        let w = norm_slashes(ws);
        let cs = norm_slashes(c);
        if cs.len() > w.len() && cs[..w.len()].eq_ignore_ascii_case(&w) && cs.as_bytes()[w.len()] == b'/' {
            Some(cs[w.len() + 1..].to_string())
        } else {
            None
        }
    });

    for raw_g in globs {
        let g = clean_filter(raw_g);
        if g.is_empty() {
            continue;
        }
        if g.starts_with('!') {
            out_globs.push(g);
            continue;
        }
        // A glob with no wildcard characters (e.g. `--glob src/components/BranchBar.tsx` or
        // `--glob frontend/src`) is really a file/dir path; resolve it smartly!
        if !has_glob_meta(&g) {
            let found = resolve_target(&g, true, &mut notes)?;
            if !found.is_empty() {
                if targets.is_empty() {
                    targets.extend(found);
                } else {
                    // Already have a path target: keep as glob matching each resolved path.
                    for f in found {
                        if ws.join(&f).is_dir() {
                            out_globs.push(format!("{f}/**"));
                        } else {
                            out_globs.push(f);
                        }
                    }
                }
                continue;
            }
        }
        // If running from a subdir (e.g. `frontend/`) and the agent wrote `--glob src/**`,
        // check if the subdir prefix exists before falling back to workspace root.
        if g.contains('/') && !g.starts_with("**/") {
            if let Some(ref cr) = cwd_rel {
                let prefix = g.split('/').next().unwrap_or("");
                if !prefix.is_empty() && !has_glob_meta(prefix) && ws.join(cr).join(prefix).exists() {
                    out_globs.push(format!("{cr}/{g}"));
                    continue;
                }
            }
        }
        out_globs.push(g);
    }

    targets.sort();
    targets.dedup();
    Ok(ResolvedScope { targets, globs: out_globs, notes, root })
}

enum RgOutcome {
    Unavailable,
    NoFilesSearched,
    Hits(Vec<Hit>),
}

fn rg_search(
    ws: &Path,
    query: &str,
    targets: &[String],
    globs: &[String],
    opts: &SearchOpts,
) -> Result<RgOutcome, String> {
    let mut cmd = command("rg");
    let max_per_file = if opts.files_only { "1000" } else if opts.limit > 80 { "50" } else { "20" };
    cmd.args([
        "-n",
        "--no-heading",
        "--with-filename",
        "--max-count",
        max_per_file,
        "--glob",
        "!.git",
        "--glob",
        "!node_modules",
        "--glob",
        "!target",
        "--glob",
        "!dist",
        // CRLF files: `$` should match before `\r\n`, as it does in the built-in fallback.
        "--crlf",
        "--max-filesize",
        "2M",
    ]);
    if opts.ignore_case {
        cmd.arg("-i");
    } else {
        cmd.arg("--smart-case");
    }
    if opts.literal {
        cmd.arg("-F");
    }
    for g in globs {
        cmd.args(["--glob", g]);
    }
    cmd.args(["--", query]);
    for t in targets {
        cmd.arg(t);
    }
    cmd.current_dir(ws);
    let Ok(out) = run_capture(cmd, Duration::from_secs(20)) else {
        return Ok(RgOutcome::Unavailable);
    };
    if out.code == 2 && out.stdout.trim().is_empty() {
        let low = out.stderr.to_lowercase();
        if low.contains("no files were searched") {
            return Ok(RgOutcome::NoFilesSearched);
        }
        let msg: String = out.stderr.trim().lines().take(4).collect::<Vec<_>>().join("\n");
        return Err(format!("search failed: {msg}"));
    }
    let re = lazy_re!(r"^(.+?):(\d+):(.*)$");
    let mut hits = Vec::new();
    for l in out.stdout.lines() {
        let Some(c) = re.captures(l) else { continue };
        let file = c[1].replace('\\', "/");
        hits.push((
            file.trim_start_matches("./").to_string(),
            c[2].parse().unwrap_or(0),
            c[3].to_string(),
        ));
    }
    Ok(RgOutcome::Hits(hits))
}

/// Translate an rg-style glob (`*`, `**`, `?`, `{a,b}`) into an anchored regex.
pub(crate) fn glob_to_regex(g: &str) -> Result<Regex, String> {
    let g = clean_filter(g);
    let cs: Vec<char> = g.chars().collect();
    let mut re = String::from("^");
    let (mut i, mut in_brace) = (0usize, false);
    while i < cs.len() {
        match cs[i] {
            '*' if cs.get(i + 1) == Some(&'*') => {
                i += 1;
                if cs.get(i + 1) == Some(&'/') {
                    i += 1;
                    re.push_str("(?:.*/)?");
                } else {
                    re.push_str(".*");
                }
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '{' => {
                in_brace = true;
                re.push_str("(?:");
            }
            '}' if in_brace => {
                in_brace = false;
                re.push(')');
            }
            ',' if in_brace => re.push('|'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    re.push('$');
    Regex::new(&re).map_err(|e| format!("invalid glob `{g}`: {e}"))
}

pub(crate) struct GlobMatcher {
    pos: Vec<(Regex, bool)>, // (regex, has_slash)
    neg: Vec<(Regex, bool)>,
}

impl GlobMatcher {
    pub(crate) fn compile(globs: &[String]) -> Result<Self, String> {
        let mut pos = Vec::new();
        let mut neg = Vec::new();
        for g in globs {
            let g = clean_filter(g);
            if g.is_empty() {
                continue;
            }
            if let Some(rest) = g.strip_prefix('!') {
                neg.push((glob_to_regex(rest)?, rest.contains('/')));
            } else {
                pos.push((glob_to_regex(&g)?, g.contains('/')));
            }
        }
        Ok(Self { pos, neg })
    }

    pub(crate) fn matches(&self, rel: &str, fname: &str) -> bool {
        let hit = |(re, has_slash): &(Regex, bool)| -> bool {
            if *has_slash {
                re.is_match(rel)
            } else {
                re.is_match(rel) || re.is_match(fname)
            }
        };
        if !self.pos.is_empty() && !self.pos.iter().any(hit) {
            return false;
        }
        if self.neg.iter().any(hit) {
            return false;
        }
        true
    }
}

/// Collect workspace files matching `targets` + `globs` (used by `builtin_search` and `replace_text`).
pub(crate) fn collect_files(
    ws: &Path,
    targets: &[String],
    globs: &[String],
) -> Result<Vec<(PathBuf, String)>, String> {
    let matcher = GlobMatcher::compile(globs)?;
    let roots: Vec<PathBuf> = if targets.is_empty() {
        vec![ws.to_path_buf()]
    } else {
        targets.iter().map(|t| if t == "." { ws.to_path_buf() } else { ws.join(t) }).collect()
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in roots {
        if root.is_file() {
            let rel = rel_of(ws, &root);
            let fname = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if matcher.matches(&rel, &fname) && seen.insert(rel.clone()) {
                out.push((root, rel));
            }
            continue;
        }
        let walk = ignore::WalkBuilder::new(&root)
            .hidden(true)
            .git_ignore(true)
            .git_exclude(true)
            .require_git(false)
            .sort_by_file_path(|a, b| a.cmp(b))
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                e.depth() == 0 || !(e.file_type().is_some_and(|t| t.is_dir()) && ignored_dir(&name))
            })
            .build();
        for e in walk.flatten() {
            if !e.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let rel = rel_of(ws, e.path());
            let fname = e.file_name().to_string_lossy();
            if !matcher.matches(&rel, &fname) {
                continue;
            }
            if seen.insert(rel.clone()) {
                out.push((e.path().to_path_buf(), rel));
            }
        }
    }
    Ok(out)
}

/// Dependency-free fallback for machines without ripgrep. Returns `(hits, files_searched)`.
pub(crate) fn builtin_search(
    ws: &Path,
    query: &str,
    targets: &[String],
    globs: &[String],
    opts: &SearchOpts,
) -> Result<(Vec<Hit>, usize), String> {
    let pat = if opts.literal { regex::escape(query) } else { query.to_string() };
    let smart = opts.ignore_case || !query.chars().any(|c| c.is_uppercase());
    let re = regex::RegexBuilder::new(&pat)
        .case_insensitive(smart)
        .build()
        .map_err(|e| format!("search failed: invalid regex: {e}"))?;
    let mut files = collect_files(ws, targets, globs)?;
    // Visit real source before lockfiles/prose so `max_total` never starves it.
    files.sort_by_key(|(_, rel)| signal_tier(rel));
    let max_per_file = if opts.files_only { 1000 } else if opts.limit > 80 { 50 } else { 20 };
    let max_total = (opts.limit * 5).max(400);
    let mut hits: Vec<Hit> = Vec::new();
    let mut searched = 0usize;
    for (full, rel) in files {
        if full.metadata().map(|m| m.len() > 2_000_000).unwrap_or(true) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&full) else { continue };
        searched += 1;
        let mut per_file = 0;
        for (i, l) in text.lines().enumerate() {
            if re.is_match(l) {
                hits.push((rel.clone(), i + 1, l.to_string()));
                per_file += 1;
                if per_file >= max_per_file {
                    break;
                }
            }
        }
        if hits.len() >= max_total {
            break;
        }
    }
    Ok((hits, searched))
}

/// Relax rooted positive globs (`src/**` -> `**/src/**`) when a monorepo prefix was omitted.
fn relax_globs(globs: &[String]) -> Option<Vec<String>> {
    let mut changed = false;
    let relaxed: Vec<String> = globs
        .iter()
        .map(|g| {
            if !g.starts_with('!') && !g.starts_with("**/") && g.contains('/') {
                changed = true;
                format!("**/{g}")
            } else {
                g.clone()
            }
        })
        .collect();
    changed.then_some(relaxed)
}

fn run_search_pass(
    ws: &Path,
    query: &str,
    targets: &[String],
    globs: &[String],
    opts: &SearchOpts,
) -> Result<Option<Vec<Hit>>, String> {
    match rg_search(ws, query, targets, globs, opts)? {
        RgOutcome::Hits(h) => Ok(Some(h)),
        RgOutcome::NoFilesSearched => Ok(None),
        RgOutcome::Unavailable => {
            let (h, searched) = builtin_search(ws, query, targets, globs, opts)?;
            if searched == 0 && !globs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(h))
            }
        }
    }
}

/// Search; when a regex finds nothing (or doesn't compile) but the query holds regex
/// metacharacters, retry once as a literal string and say so.
pub fn search(ws: &Path, query: &str, opts: &SearchOpts) -> Result<String, String> {
    search_budget(ws, query, opts, output_budget())
}

pub(crate) fn search_budget(ws: &Path, query: &str, opts: &SearchOpts, budget: usize) -> Result<String, String> {
    let first = search_once(ws, query, opts, budget);
    let retry = !opts.literal
        && query.chars().any(|c| "()[]{}.*+?^$|\\".contains(c))
        && match &first {
            Ok(t) => t.trim_end().ends_with("No matches found."),
            Err(e) => e.contains("regex"),
        };
    if !retry {
        return first;
    }
    let lit = SearchOpts { literal: true, ..opts.clone() };
    match search_once(ws, query, &lit, budget) {
        Ok(t) if !t.trim_end().ends_with("No matches found.") => {
            Ok(format!("(note: no regex matches; showing literal matches for `{query}`)\n{t}"))
        }
        _ => first,
    }
}

/// Run multiple search queries in parallel and share `output_budget()` max-min fairly: every query
/// runs with the whole budget, then the results are assembled by water-filling, so a query with no
/// hits donates its entire slice to the heavier ones and none is silently dropped.
pub fn search_many(ws: &Path, queries: &[(String, SearchOpts)]) -> Result<String, String> {
    if queries.is_empty() {
        return Err("`queries` is empty".into());
    }
    if queries.len() == 1 {
        return search(ws, &queries[0].0, &queries[0].1);
    }
    let total = output_budget();
    let results: Vec<Result<String, String>> = std::thread::scope(|s| {
        let handles: Vec<_> = queries
            .iter()
            .map(|(q, opts)| {
                let q = q.clone();
                let opts = opts.clone();
                s.spawn(move || search_budget(ws, &q, &opts, total))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("search worker panicked".into()))).collect()
    });
    let parts: Vec<(String, String)> = queries
        .iter()
        .zip(results)
        .map(|((q, _), res)| {
            let body = match res {
                Ok(t) => t,
                Err(e) => format!("Error: {e}\n"),
            };
            (format!("=== query: {q} ===\n"), body)
        })
        .collect();
    let (mut out, clipped) = assemble_fair(&parts, total, &|i, shown, all| {
        format!("…[query {} truncated: showed {shown}/{all} lines; re-run it alone or narrow path/glob]\n", i + 1)
    });
    let inner: Vec<usize> = (0..parts.len()).filter(|i| !clipped.contains(i) && looks_truncated(&parts[*i].1)).collect();
    let cut: Vec<usize> = { let mut c = clipped; c.extend(inner); c.sort_unstable(); c };
    if !cut.is_empty() {
        let names: Vec<String> = cut.iter().map(|i| format!("query {} ({})", i + 1, queries[*i].0)).collect();
        out.push_str(&format!("⚠ search budget cut: {} — re-run cut quer{} individually for full output.\n", names.join(", "), if cut.len() == 1 { "y" } else { "ies" }));
    }
    Ok(out)
}

/// Format a per-file histogram of omitted hits so the caller knows where remaining hits live.
fn overflow_histogram(remaining: &[Hit]) -> String {
    if remaining.is_empty() {
        return String::new();
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (f, _, _) in remaining {
        *counts.entry(f.as_str()).or_default() += 1;
    }
    let mut pairs: Vec<(&str, usize)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let top: Vec<String> = pairs.iter().take(6).map(|(f, n)| format!("{f} ({n})")).collect();
    let more = if pairs.len() > 6 { format!(" +{} files", pairs.len() - 6) } else { String::new() };
    format!("…[+{} more hits across: {}{more}]\n", remaining.len(), top.join(", "))
}

/// How likely a file is to be what a code search is after: 0 source, 1 tests/config data,
/// 2 prose/reports, 3 lockfiles/generated bundles. Lower tiers are listed first.
fn signal_tier(rel: &str) -> u8 {
    let lower = rel.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if name.ends_with(".lock")
        || name.ends_with(".lockb")
        || name.ends_with("-lock.json")
        || name.ends_with("-lock.yaml")
        || name == "go.sum"
        || name.ends_with(".min.js")
        || name.ends_with(".min.css")
        || matches!(ext, "map" | "tsbuildinfo" | "snap" | "svg")
    {
        return 3;
    }
    if matches!(ext, "md" | "markdown" | "txt" | "rst" | "adoc" | "log" | "csv") {
        return 2;
    }
    let is_test = super::symbols::is_test_path(&lower);
    if is_test || matches!(ext, "json" | "yaml" | "yml") {
        return 1;
    }
    0
}
/// A hit line capped at 200 chars; a cut line ends in `…` so it never looks complete.
fn clip_hit_line(raw: &str) -> String {
    let mut text: String = raw.chars().take(200).collect();
    if raw.chars().nth(200).is_some() {
        text.push('…');
    }
    text
}

/// Asking for a lockfile/bundle/doc by name or glob opts out of the demotion. Negated globs
/// (`!*.lock`) never count as asking.
fn wants_noise(scope: &ResolvedScope) -> bool {
    scope
        .targets
        .iter()
        .chain(scope.globs.iter())
        .any(|t| !t.starts_with('!') && signal_tier(t.trim_end_matches('/')) >= 2)
}

/// Hits for `query` over the resolved scope, source before prose before lockfiles (a stable sort
/// keeps discovery order within a tier). Shared by the text and the structured (`vx.json`) search.
pub(crate) fn gather_hits(ws: &Path, query: &str, opts: &SearchOpts) -> Result<(Vec<Hit>, ResolvedScope), String> {
    if query.trim().is_empty() {
        return Err("empty query".into());
    }
    let mut scope = resolve_scope(ws, opts.path.as_deref(), &opts.globs, opts.cwd.as_deref(), opts.allow_outside)?;
    // An external (read-only) search is rooted at that directory: hits, globs and context lines are
    // all resolved against it instead of the workspace.
    let root_buf = scope.root.clone();
    let ws = root_buf.as_deref().unwrap_or(ws);
    let mut hits = match run_search_pass(ws, query, &scope.targets, &scope.globs, opts)? {
        Some(h) => h,
        None => {
            // No files matched the glob at repo root: auto-retry with `**/` prefix!
            if let Some(relaxed) = relax_globs(&scope.globs) {
                match run_search_pass(ws, query, &scope.targets, &relaxed, opts)? {
                    Some(h) => {
                        scope.notes.push(format!(
                            "(note: no files matched `{}` at repo root; searched `{}` instead)",
                            scope.globs.join(", "),
                            relaxed.join(", ")
                        ));
                        h
                    }
                    None => {
                        let tops = top_level_dirs(ws);
                        let tip = if tops.is_empty() {
                            String::new()
                        } else {
                            format!(" (workspace root dirs: {})", tops.join(", "))
                        };
                        return Err(format!(
                            "no files matched glob `{}`{tip}",
                            scope.globs.join(", ")
                        ));
                    }
                }
            } else {
                let tops = top_level_dirs(ws);
                let tip = if tops.is_empty() {
                    String::new()
                } else {
                    format!(" (workspace root dirs: {})", tops.join(", "))
                };
                return Err(format!(
                    "no files matched filter `{}`{tip}",
                    scope.globs.join(", ")
                ));
            }
        }
    };
    if !wants_noise(&scope) {
        hits.sort_by_key(|h| signal_tier(&h.0));
    }
    Ok((hits, scope))
}

/// Structured `search`: `{hits: [{file, rev, line, text}], truncated}` or, with `files_only`,
/// `{files: [{file, count}], truncated}`. Shown lines are journaled like the text output, so plain
/// line numbers from these hits work as `edit` anchors.
#[allow(dead_code)] // `vx run` only
pub(crate) fn search_json(ws: &Path, query: &str, opts: &SearchOpts) -> Result<Value, String> {
    let mut res = gather_hits(ws, query, opts);
    let metachars = query.chars().any(|c| "()[]{}.*+?^$|\\".contains(c));
    let retry = !opts.literal
        && metachars
        && match &res {
            Ok((h, _)) => h.is_empty(),
            Err(e) => e.contains("regex"),
        };
    if retry {
        if let Ok(lit) = gather_hits(ws, query, &SearchOpts { literal: true, ..opts.clone() }) {
            if !lit.0.is_empty() {
                res = Ok(lit);
            }
        }
    }
    let (hits, scope) = res?;
    let limit = opts.limit.clamp(1, 500);
    if opts.files_only {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (file, _, _) in &hits {
            *counts.entry(file.as_str()).or_default() += 1;
        }
        let noise = wants_noise(&scope);
        let mut pairs: Vec<(&str, usize)> = counts.into_iter().collect();
        pairs.sort_by(|a, b| {
            let tier = |f: &str| if noise { 0 } else { signal_tier(f) };
            tier(a.0).cmp(&tier(b.0)).then_with(|| b.1.cmp(&a.1)).then_with(|| a.0.cmp(b.0))
        });
        let files: Vec<Value> = pairs.iter().take(limit).map(|(f, n)| json!({ "file": f, "count": n })).collect();
        return Ok(json!({ "files": files, "truncated": pairs.len() > limit }));
    }
    let external = scope.root.is_some();
    let base = scope.root.clone().unwrap_or_else(|| ws.to_path_buf());
    let shown = &hits[..hits.len().min(limit)];
    let mut revs: BTreeMap<&str, usize> = BTreeMap::new();
    if !external {
        let mut rows: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (file, line, _) in shown {
            rows.entry(file.as_str()).or_default().push(line.saturating_sub(1));
        }
        for (file, rows) in rows {
            let full = base.join(file);
            if let Some(rev) = std::fs::read_to_string(&full).ok().and_then(|t| journal::note_shown(&full, &Doc::parse(&t), &rows)) {
                revs.insert(file, rev);
            }
        }
    }
    let list: Vec<Value> = shown
        .iter()
        .map(|(file, line, text)| {
            json!({ "file": file, "rev": revs.get(file.as_str()).copied().unwrap_or(0), "line": line, "text": clip_hit_line(text.trim_end_matches('\r')) })
        })
        .collect();
    Ok(json!({ "hits": list, "truncated": hits.len() > limit }))
}

fn search_once(ws: &Path, query: &str, opts: &SearchOpts, budget: usize) -> Result<String, String> {
    let (mut hits, scope) = gather_hits(ws, query, opts)?;
    let external = scope.root.is_some();
    let root_buf = scope.root.clone();
    let ws = root_buf.as_deref().unwrap_or(ws);
    let asked_for_noise = wants_noise(&scope);

    let mut res = String::new();
    for n in &scope.notes {
        res.push_str(n);
        res.push('\n');
    }
    if hits.is_empty() {
        res.push_str("No matches found.");
        return Ok(res);
    }

    let limit = opts.limit.clamp(1, 500);

    if opts.files_only {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (file, _, _) in &hits {
            *counts.entry(file.as_str()).or_default() += 1;
        }
        let mut pairs: Vec<(&str, usize)> = counts.into_iter().collect();
        pairs.sort_by(|a, b| {
            let noise = |f: &str| if asked_for_noise { 0 } else { signal_tier(f) };
            noise(a.0).cmp(&noise(b.0)).then_with(|| b.1.cmp(&a.1)).then_with(|| a.0.cmp(b.0))
        });
        for (i, (f, n)) in pairs.iter().enumerate() {
            if i >= limit {
                res.push_str(&format!("…[{} more files]\n", pairs.len() - i));
                break;
            }
            res.push_str(&format!("{f} ({n} hit{})\n", if *n == 1 { "" } else { "s" }));
        }
        return Ok(res);
    }

    // With real source hits, lockfile/generated hits collapse into one trailing summary line.
    let mut noise_note = String::new();
    if !asked_for_noise && hits.iter().any(|h| signal_tier(&h.0) < 3) {
        let (keep, noise): (Vec<Hit>, Vec<Hit>) = hits.into_iter().partition(|h| signal_tier(&h.0) < 3);
        hits = keep;
        if !noise.is_empty() {
            let mut names: Vec<&str> = Vec::new();
            for h in &noise {
                if !names.contains(&h.0.as_str()) {
                    names.push(h.0.as_str());
                }
            }
            names.truncate(4);
            noise_note = format!("[+{} hits in lockfiles/generated files: {}]\n", noise.len(), names.join(", "));
        }
    }
    // Narrow searches get ±2 anchored lines by default so the agent can edit straight from the
    // result without a separate `view`. Only source/test hits count and get context; prose hits
    // follow as plain lines.
    let primary = hits.iter().take_while(|h| signal_tier(&h.0) <= 1).count();
    let narrow = if primary > 0 { primary } else { hits.len() };
    let context = if opts.context == 0 && narrow <= 12 { 2 } else { opts.context };
    let split = if context == 0 {
        0
    } else if primary > 0 {
        primary
    } else {
        hits.len()
    };
    let explicit_hashes = use_explicit_hashes(opts.hashes);
    if context > 0 {
        let ctx = context.min(10);
        // Group hit line numbers per file, preserving discovery order.
        let mut by_file: Vec<(String, Vec<usize>)> = Vec::new();
        for (file, line, _) in &hits[..split] {
            if let Some(entry) = by_file.iter_mut().find(|(f, _)| f == file) {
                entry.1.push(*line);
            } else {
                by_file.push((file.clone(), vec![*line]));
            }
        }
        let mut shown_lines = 0usize;
        let max_lines = (limit * (2 * ctx + 1)).min(400);
        let mut shown_hits = 0usize;
        for (file, mut hit_lines) in by_file {
            hit_lines.sort_unstable();
            hit_lines.dedup();
            let full = ws.join(&file);
            let Ok(text) = std::fs::read_to_string(&full) else { continue };
            let doc = Doc::parse(&text);
            let n = doc.lines.len();
            if n == 0 {
                continue;
            }
            // Merge overlapping [l - ctx ..= l + ctx] windows.
            let mut windows: Vec<(usize, usize)> = Vec::new();
            for &ln in &hit_lines {
                let a = ln.saturating_sub(ctx).max(1);
                let b = (ln + ctx).min(n);
                if let Some(last) = windows.last_mut() {
                    if a <= last.1 + 1 {
                        last.1 = last.1.max(b);
                        continue;
                    }
                }
                windows.push((a, b));
            }
            let mut file_rows: Vec<usize> = Vec::new();
            let mut file_body = String::new();
            let mut capped = false;
            for (wi, (a, b)) in windows.iter().enumerate() {
                if wi > 0 {
                    file_body.push_str("--\n");
                }
                for ln in *a..=*b {
                    if shown_lines >= max_lines || res.len() + file_body.len() + 180 > budget {
                        capped = true;
                        break;
                    }
                    let raw = &doc.lines[ln - 1];
                    let is_hit = hit_lines.binary_search(&ln).is_ok();
                    if is_hit {
                        shown_hits += 1;
                    }
                    let sep = if is_hit { "|" } else { "-" };
                    let text = clip_hit_line(raw);
                    if explicit_hashes {
                        file_body.push_str(&format!("{ln}#{}{sep}{text}\n", line_hash(raw)));
                    } else {
                        file_body.push_str(&format!("{ln}{sep}{text}\n"));
                    }
                    file_rows.push(ln - 1);
                    shown_lines += 1;
                }
                if capped {
                    break;
                }
            }
            if !file_rows.is_empty() {
                let rev_tag = if external { None } else { journal::note_shown(&full, &doc, &file_rows) }
                    .map(|r| format!(" @r{r}"))
                    .unwrap_or_default();
                res.push_str(&format!("# {file}{rev_tag}\n{file_body}"));
            }
            if capped {
                if shown_hits < hits.len() {
                    res.push_str(&overflow_histogram(&hits[shown_hits.min(hits.len())..]));
                } else {
                    res.push_str("…[more matches; narrow query, path, or --glob]\n");
                }
                res.push_str(&noise_note);
                return Ok(res);
            }
        }
        if split == hits.len() {
            res.push_str(&noise_note);
            return Ok(res);
        }
    }

    // File-grouped flat hits: group under `# file @rN` headers to avoid repeating full paths on every line.
    let mut flat_groups: Vec<(String, Vec<(usize, String)>)> = Vec::new();
    for (file, line, raw) in &hits[split..] {
        if let Some(entry) = flat_groups.iter_mut().find(|(f, _)| f == file) {
            entry.1.push((*line, raw.clone()));
        } else {
            flat_groups.push((file.clone(), vec![(*line, raw.clone())]));
        }
    }
    let mut count = 0usize;
    let mut flat_capped = false;
    for (file, file_hits) in &flat_groups {
        let full = ws.join(file);
        let doc_opt = std::fs::read_to_string(&full).ok().map(|t| Doc::parse(&t));
        let mut file_rows: Vec<usize> = Vec::new();
        let mut file_body = String::new();
        for (line, raw) in file_hits {
            if count >= limit || res.len() + file_body.len() + 180 > budget {
                flat_capped = true;
                break;
            }
            let text = clip_hit_line(raw);
            if explicit_hashes {
                file_body.push_str(&format!("{line}#{}| {}\n", line_hash(raw), text.trim_end()));
            } else {
                file_body.push_str(&format!("{line}| {}\n", text.trim_end()));
            }
            if *line >= 1 {
                file_rows.push(line - 1);
            }
            count += 1;
        }
        if !file_body.is_empty() {
            let rev_tag = doc_opt
                .as_ref()
                .filter(|_| !external)
                .and_then(|d| journal::note_shown(&full, d, &file_rows))
                .map(|r| format!(" @r{r}"))
                .unwrap_or_default();
            res.push_str(&format!("# {file}{rev_tag}\n{file_body}"));
        }
        if flat_capped {
            let rem_start = (split + count).min(hits.len());
            if rem_start < hits.len() {
                res.push_str(&overflow_histogram(&hits[rem_start..]));
            }
            break;
        }
    }
    res.push_str(&noise_note);
    Ok(res)
}
