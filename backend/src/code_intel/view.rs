//! Hashline-anchored file viewing with implicit revision binding, structural folding,
//! multi-range and multi-file batch support.

use std::path::Path;

use super::doc::{hl, plain_line, read_doc_ext, Doc};
use super::journal;
use super::symbols::{enclosing_symbol, find_symbol, lang_for, outline_budget_ext, qualified, symbols, Lang, Sym};
use super::util::{in_script_budget, is_external_note, output_budget, water_fill_budgets};

pub(crate) const MAX_VIEW_LINES: usize = 500;
/// Line cap of a `view` made from inside a `run` script.
pub(crate) const MAX_SCRIPT_VIEW_LINES: usize = 2_500;
/// One minified/generated line must not eat the whole budget (the hash stays that of the full line).
const MAX_LINE_CHARS: usize = 2_000;

#[derive(Clone, Copy, Default, Debug)]
pub struct ViewOpts {
    pub fold: bool,
    pub hashes: bool,
    /// Read-only access to an absolute path outside the workspace (`allow_outside` / `external`).
    pub allow_outside: bool,
}

/// `code` without a trailing `// comment` (left alone when quotes make the `//` ambiguous).
fn strip_line_comment(s: &str) -> &str {
    match s.find("//") {
        Some(p) if !s[..p].contains(['"', '\'']) => s[..p].trim_end(),
        _ => s.trim_end(),
    }
}

pub(crate) fn use_explicit_hashes(explicit: bool) -> bool {
    explicit || !journal::enabled()
}

pub(crate) fn show_line_fmt(doc: &Doc, i: usize, explicit_hashes: bool) -> String {
    let line = if explicit_hashes {
        hl(i + 1, &doc.lines[i])
    } else {
        plain_line(i + 1, &doc.lines[i])
    };
    let extra = line.chars().count().saturating_sub(MAX_LINE_CHARS);
    if extra == 0 {
        return line;
    }
    let mut s: String = line.chars().take(MAX_LINE_CHARS).collect();
    s.push_str(&format!(" …[+{extra} chars on this line]"));
    s
}

pub(crate) fn show_line(doc: &Doc, i: usize) -> String {
    show_line_fmt(doc, i, use_explicit_hashes(false))
}

/// Compact outline (`[start..end] signature`) of the symbols at or after row `from`, bounded by
/// `max_bytes` so a capped whole-file view never overflows the host output budget.
fn tail_outline(rel: &str, doc: &Doc, from: usize, max_bytes: usize, explicit_hashes: bool) -> String {
    if max_bytes < 160 {
        return String::new();
    }
    let Some(lang) = lang_for(rel).filter(|l| *l != Lang::Json) else { return String::new() };
    let syms = symbols(lang, &doc.to_text());
    let rest: Vec<_> = syms.iter().filter(|s| s.depth <= 1 && s.end >= from).collect();
    if rest.is_empty() {
        return String::new();
    }
    let mut out = String::from("-- outline of the rest --\n");
    let mut shown = 0usize;
    for s in rest.iter().take(40) {
        let range = if explicit_hashes {
            format!("[{}..{}]", doc.anchor(s.start), doc.anchor(s.end))
        } else {
            format!("[{}..{}]", s.start + 1, s.end + 1)
        };
        let line = format!("{}{} {}\n", "  ".repeat(s.depth), range, s.sig);
        if shown > 0 && out.len() + line.len() + 64 > max_bytes {
            break;
        }
        out.push_str(&line);
        shown += 1;
    }
    if rest.len() > shown {
        out.push_str(&format!("…[{} more symbols; `outline` lists all]\n", rest.len() - shown));
    }
    out
}

fn parse_line_range(t: &str) -> Option<(usize, Option<usize>)> {
    let re = lazy_re!(r"^(\d+)(?:#[0-9a-fA-F]{2}|@r\d+)?(?:(?:\.\.|-)(\d+)?(?:#[0-9a-fA-F]{2}|@r\d+)?)?$");
    let c = re.captures(t.trim())?;
    let a: usize = c[1].parse().ok()?;
    let b = c.get(2).and_then(|m| m.as_str().parse().ok());
    // `A` alone -> a single line; `A..` -> to the end.
    let single = !t.contains("..") && !t.contains('-');
    Some((a.max(1), if single { Some(a) } else { b }))
}

/// Resolve a `view` target (`A..B`, `Symbol`, or `@line` for enclosing symbol) to 0-based rows.
pub(crate) fn resolve_target(
    rel: &str,
    doc: &Doc,
    t: &str,
) -> Result<(usize, usize, String), String> {
    let n = doc.lines.len();
    let trimmed = t.trim();
    // `@145` -> innermost enclosing tree-sitter symbol containing line 145 (falls back to ±20 lines).
    if let Some(rest) = trimmed.strip_prefix('@') {
        if let Ok(line) = rest.parse::<usize>() {
            if line == 0 || line > n {
                return Err(format!("{rel} has only {n} line(s); line {line} is past the end"));
            }
            let row0 = line - 1;
            if let Some(lang) = lang_for(rel).filter(|l| *l != Lang::Json) {
                let syms = symbols(lang, &doc.to_text());
                if let Some(s) = enclosing_symbol(&syms, row0) {
                    return Ok((
                        s.start,
                        s.end,
                        format!("{} lines {}..{} of {n} (enclosing line {line})", qualified(s), s.start + 1, s.end + 1),
                    ));
                }
            }
            let a0 = row0.saturating_sub(20);
            let b0 = (row0 + 20).min(n - 1);
            return Ok((a0, b0, format!("lines {}..{} of {n} (around line {line})", a0 + 1, b0 + 1)));
        }
    }
    if let Some((a, b)) = parse_line_range(trimmed) {
        if a > n {
            return Err(format!("{rel} has only {n} line(s); line {a} is past the end"));
        }
        let a0 = (a - 1).min(n - 1);
        let b0 = b.map(|b| b.saturating_sub(1)).unwrap_or(n - 1).min(n - 1).max(a0);
        Ok((a0, b0, format!("lines {}..{} of {n}", a0 + 1, b0 + 1)))
    } else {
        let lang = lang_for(rel)
            .ok_or_else(|| format!("cannot resolve symbol `{trimmed}` in {rel}: unsupported language"))?;
        let syms = symbols(lang, &doc.to_text());
        let s = find_symbol(&syms, trimmed)?;
        Ok((s.start, s.end, format!("{} lines {}..{} of {n}", qualified(s), s.start + 1, s.end + 1)))
    }
}

/// True when `s` is a callable function/method whose body should be folded in `fold: true` mode.
fn is_foldable_fn(s: &Sym, doc: &Doc) -> bool {
    if s.end.saturating_sub(s.start) < 4 {
        return false;
    }
    match s.kind.as_str() {
        "function_item"
        | "function_declaration"
        | "generator_function_declaration"
        | "function_definition"
        | "method_definition"
        | "method_declaration"
        | "constructor_declaration"
        | "destructor_declaration"
        | "compact_constructor_declaration"
        | "local_function_statement"
        | "operator_declaration"
        | "conversion_operator_declaration"
        | "method"
        | "singleton_method" => true,
        "variable_declarator" | "public_field_definition" => {
            doc.lines[s.start..=s.end.min(s.start + 3)]
                .iter()
                .any(|l| l.contains("=>") || l.contains("function"))
        }
        _ => false,
    }
}

/// Compute non-overlapping fold spans `(sig_end_row, fn_end_row, fn_start_row)` for `fold: true`.
fn compute_folds(rel: &str, doc: &Doc, from: usize, to: usize) -> Vec<(usize, usize, usize)> {
    let Some(lang) = lang_for(rel).filter(|l| *l != Lang::Json) else { return Vec::new() };
    let syms = symbols(lang, &doc.to_text());
    let mut folds: Vec<(usize, usize, usize)> = Vec::new();
    for s in &syms {
        if !is_foldable_fn(s, doc) || s.end < from || s.start > to {
            continue;
        }
        // Skip leading doc comments / attributes when locating the signature's opening line.
        let mut sig_row = s.start;
        while sig_row < s.end {
            let t = doc.lines[sig_row].trim_start();
            if t.is_empty()
                || t.starts_with("//")
                || t.starts_with("/*")
                || t.starts_with('*')
                || t.starts_with("#[")
                || t.starts_with('@')
                || (lang == Lang::Py && t.starts_with('#'))
            {
                sig_row += 1;
            } else {
                break;
            }
        }
        // Advance to the end of a multi-line signature (line containing `{`, `=>`, or `:` for Python).
        let mut body_open = sig_row;
        let max_sig = (sig_row + 16).min(s.end);
        while body_open < max_sig {
            let l = &doc.lines[body_open];
            let found = if lang == Lang::Py {
                l.trim_end().ends_with(':')
            } else if lang == Lang::Ruby {
                true
            } else {
                l.contains('{') || l.contains("=>")
            };
            if found {
                break;
            }
            body_open += 1;
        }
        if s.end > body_open + 2 {
            // Skip nested functions already covered by an outer fold.
            if folds.iter().any(|&(a, b, _)| body_open >= a && s.end <= b) {
                continue;
            }
            folds.push((body_open, s.end, sig_row));
        }
    }
    folds.sort_by_key(|f| f.0);
    folds
}

#[allow(dead_code)]
pub fn view(ws: &Path, path: &str, target: Option<&str>, cwd: Option<&Path>) -> Result<String, String> {
    view_with_opts(ws, path, target, cwd, ViewOpts::default())
}

pub fn view_with_opts(ws: &Path, path: &str, target: Option<&str>, cwd: Option<&Path>, opts: ViewOpts) -> Result<String, String> {
    // A script reads big files into JS memory, so it gets more than one screen (still byte-capped).
    let max_lines = if in_script_budget() { MAX_SCRIPT_VIEW_LINES } else { MAX_VIEW_LINES };
    view_budget(ws, path, target, cwd, max_lines, output_budget(), opts)
}

/// [`view`] with an explicit per-file line/byte budget (a batch splits one budget across files).
pub(crate) fn view_budget(
    ws: &Path,
    path: &str,
    target: Option<&str>,
    cwd: Option<&Path>,
    max_lines: usize,
    max_bytes: usize,
    opts: ViewOpts,
) -> Result<String, String> {
    let target = target.map(str::trim).filter(|t| !t.is_empty());
    let (path, inline) = split_view_spec(path);
    let target = target.or(inline);
    let (full, rel, doc, note) = read_doc_ext(ws, path, cwd, opts.allow_outside)?;
    let external = note.as_deref().is_some_and(is_external_note);
    let prefix = note.map(|n| format!("{n}\n")).unwrap_or_default();
    let n = doc.lines.len();
    if n == 0 {
        return Ok(format!("{prefix}# {rel} (empty)\n"));
    }
    let explicit_hashes = use_explicit_hashes(opts.hashes);
    let parts: Vec<&str> = match target {
        Some(t) if t.contains(',') => t.split(',').map(str::trim).filter(|p| !p.is_empty()).collect(),
        Some(t) => vec![t],
        None => Vec::new(),
    };
    let mut shown_rows: Vec<usize> = Vec::new();

    if parts.len() <= 1 {
        let (from, to, label): (usize, usize, Option<String>) = match parts.first().copied() {
            None => (0, n - 1, None),
            Some(t) => {
                let (a0, b0, l) = resolve_target(&rel, &doc, t)?;
                (a0, b0, Some(l))
            }
        };
        let folds = if opts.fold { compute_folds(&rel, &doc, from, to) } else { Vec::new() };
        let fold_tag = if opts.fold { ", folded" } else { "" };
        // Reserve header space; fill in `@rN` after noting displayed rows.
        let mut body = String::new();
        let header_budget = prefix.len() + rel.len() + 64;
        let body_budget = max_bytes.saturating_sub(header_budget).max(512);
        // Keep room for tail_outline when viewing a whole file.
        let tail_reserve = if label.is_none() && !opts.fold { (body_budget / 6).min(1200) } else { 0 };
        let line_budget = body_budget.saturating_sub(tail_reserve).max(400);

        let mut i = from;
        let mut shown = 0usize;
        while i <= to {
            let (line_text, next_i) = if let Some(&(_, fn_end, fn_start)) = folds.iter().find(|&&(open, _, _)| open == i) {
                let raw = strip_line_comment(&doc.lines[i]);
                let collapsed = if raw.ends_with('{') {
                    format!("{raw} … }} // lines {}..{} ({} lines)", fn_start + 1, fn_end + 1, fn_end - fn_start + 1)
                } else {
                    format!("{raw} … // lines {}..{} ({} lines)", fn_start + 1, fn_end + 1, fn_end - fn_start + 1)
                };
                let formatted = if explicit_hashes {
                    format!("{}#{}|{}", i + 1, super::doc::line_hash(&doc.lines[i]), collapsed)
                } else {
                    format!("{}|{}", i + 1, collapsed)
                };
                (formatted, (fn_end + 1).min(to + 1))
            } else {
                (show_line_fmt(&doc, i, explicit_hashes), i + 1)
            };
            if shown >= max_lines || (shown > 0 && body.len() + line_text.len() + 120 > line_budget) {
                body.push_str(&format!(
                    "…[{} more lines; continue with {}:{}..{}{}]\n",
                    to + 1 - i,
                    rel,
                    i + 1,
                    to + 1,
                    if opts.fold { "?fold" } else { "" }
                ));
                if label.is_none() {
                    let rem = body_budget.saturating_sub(body.len());
                    body.push_str(&tail_outline(&rel, &doc, i, rem, explicit_hashes));
                }
                break;
            }
            shown_rows.push(i);
            body.push_str(&line_text);
            body.push('\n');
            shown += 1;
            i = next_i;
        }
        let rev_tag = if external { None } else { journal::note_shown(&full, &doc, &shown_rows) }
            .map(|r| format!(" @r{r}"))
            .unwrap_or_default();
        let header = match &label {
            Some(l) => format!("{prefix}# {rel}{rev_tag} {l}{fold_tag}\n"),
            None => format!("{prefix}# {rel}{rev_tag} ({n} lines{fold_tag})\n"),
        };
        return Ok(format!("{header}{body}"));
    }

    // Multi-range / multi-symbol view within a single file.
    let mut sections: Vec<(usize, usize, String)> = Vec::with_capacity(parts.len());
    for p in parts {
        sections.push(resolve_target(&rel, &doc, p)?);
    }
    let header_budget = prefix.len() + rel.len() + 64;
    let body_budget = max_bytes.saturating_sub(header_budget).max(512);
    let mut body = String::new();
    let mut shown = 0usize;
    'outer: for (si, (from, to, label)) in sections.iter().enumerate() {
        body.push_str(&format!("-- {label} --\n"));
        for i in *from..=*to {
            let line = show_line_fmt(&doc, i, explicit_hashes);
            if shown >= max_lines || (shown > 0 && body.len() + line.len() + 100 > body_budget) {
                let mut spec = format!("{}..{}", i + 1, to + 1);
                for (f, t, _) in &sections[si + 1..] {
                    spec.push_str(&format!(",{}..{}", f + 1, t + 1));
                }
                body.push_str(&format!("…[budget reached; continue with {rel}:{spec}]\n"));
                break 'outer;
            }
            shown_rows.push(i);
            body.push_str(&line);
            body.push('\n');
            shown += 1;
        }
    }
    let rev_tag = if external { None } else { journal::note_shown(&full, &doc, &shown_rows) }
        .map(|r| format!(" @r{r}"))
        .unwrap_or_default();
    Ok(format!("{prefix}# {rel}{rev_tag} ({n} lines, {} sections)\n{body}", sections.len()))
}

/// Split a CLI `file[:target]` spec, preserving Windows drive letters (`C:\...`).
pub fn split_view_spec(spec: &str) -> (&str, Option<&str>) {
    let s = spec.trim();
    // Split at the FIRST colon so `a.rs:Foo:7` keeps `Foo:7` as the target, skipping a
    // Windows drive letter like `C:\foo` or `C:/foo`.
    let b = s.as_bytes();
    let from = if b.len() > 1 && b[1] == b':' && b[0].is_ascii_alphabetic() { 2 } else { 0 };
    let Some(idx) = s[from..].find(':').map(|i| i + from) else { return (s, None) };
    let after = &s[idx + 1..];
    if after.is_empty() || after.contains('/') || after.contains('\\') {
        return (s, None);
    }
    (&s[..idx], Some(after))
}

#[allow(dead_code)]
pub fn view_many(ws: &Path, specs: &[String], cwd: Option<&Path>) -> Result<String, String> {
    view_many_with_opts(ws, specs, cwd, ViewOpts::default())
}

/// Batch view multiple `file[:target][?outline|?fold]` specs in one call. Every spec is measured
/// at the full budget, then the byte budget is split max-min fairly (water-filling): small files
/// keep all they need and the slack goes to the big ones, whatever their order. Only files over
/// their share are re-rendered, so their continuation hints stay exact.
pub fn view_many_with_opts(ws: &Path, specs: &[String], cwd: Option<&Path>, opts: ViewOpts) -> Result<String, String> {
    if specs.is_empty() {
        return Err("no files specified".into());
    }
    let total_budget = output_budget();
    let render = |raw: &str, max_bytes: usize, max_lines: usize| -> String {
        // Support inline `?outline` and `?fold` modifiers inside batch specs!
        let (clean_spec, mode) = match raw.trim().rsplit_once('?') {
            Some((head, m @ ("outline" | "fold"))) => (head, Some(m)),
            _ => (raw.trim(), None),
        };
        let (p, t) = split_view_spec(clean_spec);
        if mode == Some("outline") {
            outline_budget_ext(ws, p, cwd, max_bytes, opts.allow_outside).unwrap_or_else(|e| format!("# {raw}: {e}\n"))
        } else {
            let item_opts = ViewOpts { fold: opts.fold || mode == Some("fold"), ..opts };
            view_budget(ws, p, t, cwd, max_lines, max_bytes, item_opts).unwrap_or_else(|e| format!("# {raw}: {e}\n"))
        }
    };
    let mut chunks: Vec<String> = specs.iter().map(|raw| render(raw, total_budget, MAX_VIEW_LINES)).collect();
    let lens: Vec<usize> = chunks.iter().map(|c| c.len() + 1).collect();
    let allocs = water_fill_budgets(&lens, total_budget, 1_200);
    let cut: Vec<usize> = (0..specs.len()).filter(|&i| lens[i] > allocs[i]).collect();
    if !cut.is_empty() {
        let kept_lines: usize = (0..specs.len()).filter(|i| !cut.contains(i)).map(|i| chunks[i].lines().count()).sum();
        let max_lines = (MAX_VIEW_LINES.saturating_sub(kept_lines) / cut.len()).max(25);
        for &i in &cut {
            chunks[i] = render(&specs[i], allocs[i], max_lines);
        }
    }
    let mut out = String::new();
    for chunk in chunks {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&chunk);
    }
    Ok(out)
}
